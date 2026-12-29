# External effect helpers

An **external effect helper** is a separate program that offers effects to EffectCraft. Each
helper runs as a child process and talks to EffectCraft over the protocol below. EffectCraft
registers every effect a helper lists as an ordinary plug-in effect: it shows up in Effects &
Presets, has normal properties (keyframes, expressions, Effect Controls) and renders through
the helper. Helpers exist to run native code, such as an OpenFX plug-in host, **outside**
EffectCraft's process. If a helper crashes or hangs, EffectCraft shows the error on the effect
and carries on. See [ADR 0001](adr/0001-external-effect-helpers.md) for why.

## Using helpers

| What | How |
|---|---|
| Install | Put the helper program (`effectcraft-helper-<name>`, `.exe` on Windows) in `helpers/` next to EffectCraft, in `helpers/` in the [settings folder](preferences.md), or in a folder named in `EFFECTCRAFT_HELPER_PATH` (a path list; entries can be programs or folders). Subfolders one level down are searched too. |
| Start | Helpers run native code, so nothing starts them unless the user asks: Effect ▸ Scan for Effect Helpers (`effect.helpers.scan`) starts them. To start them every time EffectCraft launches, and in every headless `effectcraft-cli` session (not `--bridge` sessions, which use the running app's helpers, and not `bench`), opt in with `EFFECTCRAFT_HELPERS=1`. It is an environment variable, not a setting, so writing to the settings folder can't turn it on. Agents confined with `--automation-read-root` / `--automation-write-root` can't run `effect.helpers.scan` or `effect.helpers.load` themselves (the variable, set by whoever starts the CLI, still starts the helpers), and scripts can run them only with Allow Scripts to Write Files and Access Network on. |
| Load more plug-ins | Effect ▸ Load Plug-ins Through Helper… (`effect.helpers.load {path}`) hands a file or folder to the helpers that accept it (an OpenFX helper takes `.ofx` plug-ins and `.ofx.bundle` folders). |
| Inspect | `effect.helpers.list` → `{helpers: [{program, name, version, loads, running, effects, restarts, error}], blocked}`; `effect.plugins.list` shows each effect's `source` (`helper: …`) and last render `error`. |
| Saved projects | A project saved with an older helper keeps working when the helper gains parameters: when the helper registers its effects (also after the project opened), the effects already in the project get the new parameters at their defaults and keep the values they have. A parameter the helper dropped stays in the project with its value but is hidden, and shows again when a later helper version has it. Two cases are exceptions: a parameter that comes back as another kind (a slider that returns as a point) starts again at its default, and a dropdown that comes back stays hidden, because its option labels were not kept, so the helper uses its own default for it. |
| Errors | A failed render leaves the frame as it was and puts ⚠ after the effect's name in Effect Controls (hover for the message). The next render starts the helper again. An effect that stops its helper 3 times is turned off and listed in `helper_blocklist.txt` in the settings folder. `effect.helpers.scan {"retry": true}` turns it back on. A helper that stops 5 times in a minute stays off until the next scan. |
| Timeouts | `EFFECTCRAFT_HELPER_TIMEOUT` (seconds per render step, default 120) and `EFFECTCRAFT_HELPER_LOAD_TIMEOUT` (start-up, describe, load; default 600). A helper idle for 30 s is pinged before it is used again. |

Helpers are not available in the web build.

## Protocol (version 1)

EffectCraft starts the helper with the single argument `--effectcraft-helper`, with stdin,
stdout and stderr piped. The environment variable `EFFECTCRAFT_HELPER_STATE_DIR` names a folder
where the helper may keep its own records (for example, plug-ins that crashed it while
loading).

- **Requests** (EffectCraft → helper): one JSON object per line on stdin.
- **Replies** (helper → EffectCraft): one JSON object per line on stdout, prefixed with
  `@ec-helper ` (with the space). Lines without the prefix, or text before it, are logged and
  otherwise ignored, so plug-ins that print to stdout don't break the protocol. stderr is
  logged (whatever bytes it holds).
- Every object has an `"op"`. Lines are at most 256 MB.
- The helper exits when stdin closes or on `shutdown`.

### Frame exchange file

Pixels never go through the pipe. EffectCraft creates a file (in `/dev/shm` on Linux when
available, otherwise the temp folder) and names it in `hello`. Images are addressed by an
**image ref**:

```json
{"offset": 0, "width": 1920, "height": 1080, "origin": [0, 0], "scale": 1}
```

The image is `width × height` pixels starting `offset` bytes into the file. Each pixel is
premultiplied RGBA as four `f32`s in native byte order (16 bytes), rows top to bottom, and an
image is at most 2²⁸ pixels. `origin` is the buffer position of layer pixel (0, 0); `scale` is
buffer pixels per layer pixel. EffectCraft decides every offset, so the helper only reads and
writes where it's told. On Unix, EffectCraft unlinks the file once the helper has opened it, so
nothing is left behind if either side dies. Helpers may map the file instead of reading it.

### Messages

| Request | Reply | |
|---|---|---|
| `{"op":"hello","version":1,"frames":"<path>"}` | `{"op":"hello","version":1,"name":"OpenFX","helper_version":"1.0","loads":["ofx"]}` | First message. The helper opens `frames` read/write. `loads` lists the extensions `load` accepts. A different `version` means EffectCraft won't use the helper. |
| `{"op":"describe"}` | `{"op":"effects","effects":[{"manifest":{…},"padding":true,"custom_ui":false,"external_editor":false}],"errors":["…"]}` | `manifest` is a [plug-in API 2 manifest](plugins.md#plug-in-api-2-native-plug-ins) (id, name, category, params). `padding: true` means EffectCraft asks `padding` before each render. `custom_ui` and `external_editor` are optional (`#[serde(default)]`, defaulting to `false`) for backward compatibility with older helpers. |
| `{"op":"load","path":"…"}` | `effects` (only the new ones) or `error` | A file or folder the user picked. Replayed after a restart. |
| `{"op":"padding","effect":"…","instance":7,"time":1.0,"scale":1.0,"layer_size":[w,h],"flat":[…],"texts":[…]}` | `{"op":"padding","pixels":3}` | Transparent pixels to add on each side before the render (at most 4096). |
| `{"op":"render","effect":"…","instance":7,"time":1.0,"frame":<image ref>,"layer_size":[w,h],"flat":[…],"texts":[…],"key_times":{"amount":[0.0,0.5]},"frame_rate":30,"frame_range":[0,10]}` | callbacks, then `{"op":"done"}` or `{"op":"error","message":"…"}` | Process `frame` in place: read it, write the result to the same ref, reply `done`. `flat` / `texts` are the parameter values flattened by plug-in API 2 rules. `key_times` is optional and lists stored key times in ascending layer seconds by declared parameter id. Static parameters are omitted. `instance` identifies the applied effect (stable across frames). `frame_range` is the layer's source range in layer-time seconds, or `null`. |
| `{"op":"open_editor","session_id":"…","ipc_addr":"unix:///…","auth_token":"…","exchange_path":"/dev/shm/…","effect":"…","param_id":"…","time":1.0,"title":"…","state":"…","flat":[…],"texts":[…],"input":<image ref>\|null,"layer_size":[w,h],"comp_size":[w,h],"fps":30}` | `{"op":"editor_opened","session_id":"…"}` or `error` | Launch a standalone external editor window (see [External Editor Session](#external-editor-session)). The helper must spawn the editor process/thread and reply immediately without blocking the main pipe. |
| `{"op":"destroy","instance":7}` | none | The instance is gone; free what it holds. |
| `{"op":"ping"}` | `{"op":"pong"}` | Heartbeat. |
| `{"op":"shutdown"}` | none | Exit. |

**Callbacks and notifications during a render.** Before it replies `done`, the helper may ask:

| Helper sends | EffectCraft answers |
|---|---|
| `{"op":"input_at","time":t}` | `{"op":"image","image":<image ref>\|null}`: the effect's input (the layer, its masks, the effects above) at layer time `t`, in its own extent. |
| `{"op":"layer_input","param":"<layer param id>","time":t}` | `image`: that layer at layer time `t` with effects and masks, resampled into this frame's grid. |
| `{"op":"params_at","time":t}` | `{"op":"params","values":[[flat…],[texts…]]\|null}` |
| `{"op":"progress","instance":7,"done":12,"total":120,"message":"…"}` | none (one-way notification). Updates the live progress bar for `instance` in Effect Controls without blocking `input_at` / `layer_input` / `params_at` / `done` / `error`. `message` is optional; `total == 0` shows an indeterminate progress indicator. Cleared automatically when the render finishes (`done` or `error`), when the helper exits/crashes, or on `destroy`. Backward compatible with protocol version 1 (helpers that never send `progress` behave unchanged; headless / CLI mode safely ignores UI repaint). |

While a helper waits for an answer, EffectCraft may send another `render` (or `padding`). This
happens when producing the answer needs an effect of the same helper: for example, motion blur
asking for the previous frame of a layer that also has a retime effect from the same helper.
The helper must serve it completely (with its own callbacks, nested up to 16 deep) and then
keep waiting. Images for callbacks are placed after the frame in the exchange file and freed
when the render ends.

### Errors and restarts

`error` replies are per request: the helper carries on. EffectCraft stops (kills) the helper
when it exits, closes stdout, sends a reply that doesn't parse or doesn't fit, or misses a
timeout, or stops reading its stdin for longer than the timeout. The request then fails. The next request starts a fresh process, runs `hello`, replays
earlier `load`s and recreates instances lazily: the helper sees a `render` for an `instance` it
doesn't know and creates it.

## External Editor Session

Protocol version stays **`1`**. Plug-ins that need a full native GPU window (for example `wgpu` +
`winit`/`egui`, similar to Optical Flares, Element 3D, or Magic Bullet Looks) can opt into an
**External Editor Session** without changing existing helpers or blocking the main render pipe.

### Capability declaration and fallback

- On a `custom_ui` parameter (`PluginParamKind::CustomUi`), set `"externalEditor": true`
  (defaults to `false`; omitted fields keep older manifests and `.ecproj` files compatible).
- On `RemoteEffect` (returned by `describe`/`load`), `"external_editor": true` is optional
  (`#[serde(default)]`). `effectcraft_helper_host::serve` fills it automatically when any
  `custom_ui` parameter sets `externalEditor: true`.
- Triggering the editor: when the target parameter supports an external editor, clicking `↗` in
  Effect Controls or returning `{"openPopout": true}` / `{"openExternalEditor": true}` from
  `ui_event` launches (or focuses) the external editor session. Returning `false` closes it.
- Fallback: inline `custom_ui` widgets (`ui_pixels` / `ui_draw` / `ui_event`) and `egui::Viewport`
  pop-outs remain unchanged for plug-ins that do not declare `externalEditor`. Setting
  `EFFECTCRAFT_EXTERNAL_EDITOR=0` (or `EFFECTCRAFT_POPOUT_EMBEDDED=1`) forces the legacy fallback
  even when a plug-in supports external editors.

### Launch handshake (main pipe)

EffectCraft prepares a dedicated per-session IPC endpoint and a dedicated per-session
`Exchange` file, optionally writes the initial input frame (up to 2048 px on the long edge),
and sends `open_editor` over the helper's main stdin pipe from a background thread:

```json
{
  "op": "open_editor",
  "session_id": "ed-12345-1",
  "ipc_addr": "unix:///run/user/1000/ec-ed-12345-1.sock",
  "auth_token": "0123456789abcdef0123456789abcdef",
  "exchange_path": "/dev/shm/effectcraft-helper-12345-2-999.frames",
  "effect": "org.example.looks",
  "param_id": "editor",
  "time": 1.0,
  "title": "Looks — Editor",
  "state": "{}",
  "flat": [0.5, 1.0],
  "texts": ["{}"],
  "input": {"offset": 0, "width": 1920, "height": 1080, "origin": [0, 0], "scale": 1},
  "layer_size": [1920, 1080],
  "comp_size": [1920, 1080],
  "fps": 24.0
}
```

The helper must spawn the editor process or thread immediately and reply:

```json
@ec-helper {"op":"editor_opened","session_id":"ed-12345-1"}
```

(or `@ec-helper {"op":"error","message":"..."}`). After replying, the main pipe and
`try_take_turn` lock are completely free for background rendering; all editor interaction runs
on the per-session endpoint below.

### Per-session IPC transport

- **Linux / macOS**: Unix Domain Socket at `unix://<path>` created with `0o600` permissions
  (placed in `$XDG_RUNTIME_DIR` when short enough, otherwise the temp directory).
- **Windows**: Loopback TCP at `tcp://127.0.0.1:<port>` protected by the per-session
  `auth_token`.
- Control messages are **newline-delimited JSON objects without the `@ec-helper ` prefix**.
- Pixels never travel on the socket.
- The first message from the editor must be `hello` with the exact `session_id` and
  `auth_token`; unauthorized connections are dropped while the listener keeps waiting.

#### Editor → Host

| Message | Meaning |
|---|---|
| `{"op":"hello","session_id":"…","auth_token":"…"}` | Required handshake. |
| `{"op":"request_frame","time":1.5,"max_dim":1024}` | Ask EffectCraft to render the real input pixels before this effect (including layers below for adjustment layers) at optional layer time `time` (seconds, default: current time), proportionally downscaled to optional `max_dim`, and write them into the session `Exchange` file. |
| `{"op":"preview_params","set_params":[{"id":"amount","value":0.6}],"merge_key":"drag"}` | Apply throttled live parameter updates via `prop.set` folded under one undo merge group. `setParams` and `mergeKey` are also accepted as aliases. |
| `{"op":"commit","set_params":[{"id":"amount","value":0.8}]}` | Apply final parameter values, fold into the active preview merge group, and end the undo group cleanly. |
| `{"op":"cancel"}` | Discard live previews, restore the pre-open effect snapshot (undoing cleanly when uninterrupted), and close the session. |
| `{"op":"closed"}` | Notify the host that the editor window has exited so the socket and exchange file can be cleaned up. |

#### Host → Editor

| Message | Meaning |
|---|---|
| `{"op":"frame_ready","time":1.5,"image":{"offset":0,"width":1024,"height":576,"origin":[0,0],"scale":0.5333},"layer_size":[1920,1080],"comp_size":[1920,1080]}` | The requested input frame is ready in the session `Exchange` file. |
| `{"op":"frame_error","message":"…"}` | Evaluating or writing the requested input frame failed. |
| `{"op":"params_changed","time":1.5,"state":"…","flat":[…],"texts":[…]}` | One-way sync when the host timeline time or effect parameters change (echoes of the editor's own `preview_params` / `commit` are suppressed). |
| `{"op":"focus"}` | Sent when the user clicks `↗` again while the session is already open (bring existing window to front if the platform permits). |
| `{"op":"close"}` | Sent when the layer/effect is deleted, the project switches/closes, or EffectCraft exits. |

### Per-session frame exchange layout

The session `Exchange` file uses the same pixel layout as the main render exchange
(premultiplied RGBA `f32`, 16 bytes/pixel, row-major, row 0 on top, mode `0o600`, `/dev/shm` on
Linux). Unlike the main render exchange, the file name remains on disk until the session closes
so the editor can open `exchange_path` asynchronously or per-frame. The host writes frames into
64-byte-aligned ping-pong non-overlapping offsets so an in-progress read of the previous frame
is not overwritten, and removes both the socket and exchange file when the session ends.

### Platform windowing note

External editors run as independent top-level OS windows. On Linux Wayland, cross-process
modal parenting equivalent to Windows HWND `SetParent` is not reliably available, so `focus` is
best-effort and the editor is managed as a standalone window.

### Minimal Rust example

```rust
use effectcraft_effects::plugin::{OpenEditorRequest, UiParamUpdate};
use effectcraft_helper_host::editor_session::{EditorClient, EditorToHost, HostToEditor};
use effectcraft_helper_host::frames::Exchange;
use effectcraft_helper_host::protocol::ImageRef;

fn run_editor(req: OpenEditorRequest) -> Result<(), String> {
    let mut client = EditorClient::connect(&req.ipc_addr)?;
    client.hello(&req.session_id, &req.auth_token)?;
    let mut exchange = Exchange::open(std::path::Path::new(&req.exchange_path))
        .map_err(|e| e.to_string())?;

    if let Some(input) = req.input {
        let _pixels: Vec<[f32; 4]> = exchange.read(&ImageRef::from(input))?;
    }
    client.send(&EditorToHost::RequestFrame { time: Some(req.time), max_dim: Some(1280) })?;
    if let Some(HostToEditor::FrameReady { image, .. }) = client.recv()? {
        let _pixels: Vec<[f32; 4]> = exchange.read(&image)?;
    }

    client.send(&EditorToHost::PreviewParams {
        set_params: vec![UiParamUpdate { id: "amount".into(), value: serde_json::json!(0.5) }],
        merge_key: Some("drag".into()),
    })?;
    client.send(&EditorToHost::Commit {
        set_params: vec![UiParamUpdate { id: "amount".into(), value: serde_json::json!(0.75) }],
    })?;
    client.send(&EditorToHost::Closed {})
}
```

## Writing a helper

Any language works: read lines, write prefixed lines, read and write a file. Rust helpers can
use `effectcraft_helper_host::serve::serve` with a `Provider` that lists `EffectPlugin`s;
`crates/helper-host/tests/it/main.rs` is a complete example and the protocol test that runs
in `cargo xtask ci`. An unofficial OpenFX helper built this way lives in its own repository,
[ec-extension-ofx](https://github.com/glumbis/ec-extension-ofx).

Hardware video encoding through a helper is specified, as a proposal, in
[video-helper-protocol.md](video-helper-protocol.md) ([RFC-0031](https://github.com/storytold/craft-contrib/blob/main/rfcs/0031-hardware-video-helper.md)).
