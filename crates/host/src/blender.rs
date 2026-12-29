//! Native dual-mode Blender 3D rendering backend.
//!
//! - **Live Link mode**: tries a per-layer or global local endpoint served by
//!   `tools/blender-bridge/effectcraft_live_addon.py` inside an open, unsaved
//!   Blender GUI session (never touches port 9877):
//!   - Linux / macOS: Unix Domain Socket at
//!     `/tmp/effectcraft-blender-live-<uid>-L<layer_id>.sock` (per-layer) or
//!     `/tmp/effectcraft-blender-live-<uid>.sock` (global)
//!   - Windows: authenticated `127.0.0.1` loopback TCP discovered via
//!     `%TEMP%\effectcraft-blender-live-L<layer_id>.json` (per-layer) or
//!     `%TEMP%\effectcraft-blender-live.json` (global)
//!   - Override on any platform with `EFFECTCRAFT_BLENDER_SOCKET` (Unix socket
//!     path on Unix, or `tcp://127.0.0.1:<port>` loopback endpoint).
//! - **Resident headless mode**: lazily spawns a background Blender process
//!   running `ec_blender_worker.py` and keeps the `.blend` scene hot in memory.
//!
//! Pixel interchange uses `/dev/shm` on Linux (falling back to
//! `std::env::temp_dir()` on macOS, Windows, or when `/dev/shm` is unavailable):
//! EffectCraft card textures are written as raw premultiplied linear RGBA f32
//! (cached by `(layer_id, content_hash)`), and Blender outputs uncompressed
//! 16-bit half-float RGBA OpenEXR.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
#[cfg(unix)]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use effectcraft_engine::render::Image;
use effectcraft_engine::render::three_d::blender::{
    BlenderBackend, BlenderCustomPropDesc, BlenderCustomValue, BlenderEngine, BlenderLiveStatus, BlenderLiveSyncRequest, BlenderLiveUpdate,
    BlenderSceneRequest, BlenderTransformMode,
};
use serde_json::{Value, json};

const WORKER_CORE_PY: &str = include_str!("../../../tools/blender-bridge/ec_blender_core.py");
const WORKER_MAIN_PY: &str = include_str!("../../../tools/blender-bridge/ec_blender_worker.py");
const WORKER_LIVE_ADDON_PY: &str = include_str!("../../../tools/blender-bridge/effectcraft_live_addon.py");
const REPLY_PREFIX: &str = "@ec-bl ";
static GLOBAL_SEQ: AtomicU64 = AtomicU64::new(1);

type FileMeta = Option<(u64, Option<SystemTime>)>;

fn shm_dir() -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        let p = Path::new("/dev/shm");
        if p.is_dir() {
            return p.to_path_buf();
        }
    }
    std::env::temp_dir()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LiveEndpoint {
    #[cfg(unix)]
    Unix(PathBuf),
    Tcp {
        addr: SocketAddr,
        token: Option<String>,
        info_path: Option<PathBuf>,
    },
}

impl LiveEndpoint {
    fn label(&self) -> String {
        match self {
            #[cfg(unix)]
            LiveEndpoint::Unix(p) => p.to_string_lossy().into_owned(),
            LiveEndpoint::Tcp { addr, .. } => format!("tcp://{addr}"),
        }
    }
}

fn parse_loopback_tcp(raw: &str) -> Option<SocketAddr> {
    let trimmed = raw.trim();
    let addr_str = trimmed.strip_prefix("tcp://").unwrap_or(trimmed);
    let addr: SocketAddr = addr_str.parse().ok()?;
    addr.ip().is_loopback().then_some(addr)
}

#[cfg(unix)]
fn parse_uid_from_proc_status(text: &str) -> Option<u32> {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Uid:")
            && let Some(first) = rest.split_whitespace().next()
            && let Ok(id) = first.parse::<u32>()
        {
            return Some(id);
        }
    }
    None
}

#[cfg(unix)]
fn effective_uid() -> u32 {
    static UID: OnceLock<u32> = OnceLock::new();
    *UID.get_or_init(|| {
        if let Ok(raw) = std::env::var("UID")
            && let Ok(id) = raw.trim().parse::<u32>()
        {
            return id;
        }
        if let Ok(text) = std::fs::read_to_string("/proc/self/status")
            && let Some(id) = parse_uid_from_proc_status(&text)
        {
            return id;
        }
        if let Ok(out) = Command::new("id").arg("-u").output()
            && out.status.success()
            && let Ok(s) = std::str::from_utf8(&out.stdout)
            && let Ok(id) = s.trim().parse::<u32>()
        {
            return id;
        }
        0
    })
}

#[cfg(not(unix))]
fn live_info_path() -> PathBuf {
    std::env::temp_dir().join("effectcraft-blender-live.json")
}

#[cfg(not(unix))]
fn layer_live_info_path(layer_id: u64) -> PathBuf {
    std::env::temp_dir().join(format!("effectcraft-blender-live-L{layer_id}.json"))
}

#[cfg(unix)]
fn layer_unix_socket_path(layer_id: u64) -> PathBuf {
    PathBuf::from(format!("/tmp/effectcraft-blender-live-{}-L{layer_id}.sock", effective_uid()))
}

#[cfg(any(not(unix), test))]
fn read_live_info(path: &Path) -> Option<LiveEndpoint> {
    let raw = std::fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let host = val.get("host").and_then(Value::as_str).unwrap_or("127.0.0.1");
    let port = val.get("port").and_then(Value::as_u64).and_then(|p| u16::try_from(p).ok())?;
    let addr = parse_loopback_tcp(&format!("{host}:{port}"))?;
    let token = val.get("token").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    Some(LiveEndpoint::Tcp { addr, token, info_path: Some(path.to_path_buf()) })
}

fn live_endpoint() -> Option<LiveEndpoint> {
    if let Ok(custom) = std::env::var("EFFECTCRAFT_BLENDER_SOCKET") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            if let Some(addr) = parse_loopback_tcp(trimmed) {
                let token = std::env::var("EFFECTCRAFT_BLENDER_TOKEN").ok().filter(|s| !s.is_empty());
                return Some(LiveEndpoint::Tcp { addr, token, info_path: None });
            }
            if trimmed.starts_with("tcp://") {
                log::warn!("blender3d: refusing non-loopback or invalid EFFECTCRAFT_BLENDER_SOCKET={trimmed}");
                return None;
            }
            #[cfg(unix)]
            return Some(LiveEndpoint::Unix(PathBuf::from(trimmed)));
            #[cfg(not(unix))]
            {
                log::warn!("blender3d: Unix socket path is unsupported on this OS: {trimmed}");
                return None;
            }
        }
    }
    #[cfg(unix)]
    {
        Some(LiveEndpoint::Unix(PathBuf::from(format!("/tmp/effectcraft-blender-live-{}.sock", effective_uid()))))
    }
    #[cfg(not(unix))]
    {
        read_live_info(&live_info_path())
    }
}

fn layer_live_endpoint(layer_id: u64) -> Option<LiveEndpoint> {
    #[cfg(unix)]
    {
        Some(LiveEndpoint::Unix(layer_unix_socket_path(layer_id)))
    }
    #[cfg(not(unix))]
    {
        read_live_info(&layer_live_info_path(layer_id))
    }
}

/// Resolve the Blender executable across Linux, macOS and Windows.
pub fn find_blender_executable() -> Option<String> {
    if let Ok(custom) = std::env::var("EFFECTCRAFT_BLENDER") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let path_bin = if cfg!(windows) { "blender.exe" } else { "blender" };
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(path_bin);
            if candidate.is_file() {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let app_bin = Path::new("/Applications/Blender.app/Contents/MacOS/Blender");
        if app_bin.is_file() {
            return Some(app_bin.to_string_lossy().into_owned());
        }
    }
    #[cfg(windows)]
    {
        let mut found = Vec::new();
        for env_key in ["ProgramFiles", "ProgramW6432"] {
            if let Some(root) = std::env::var_os(env_key) {
                let bf = PathBuf::from(root).join("Blender Foundation");
                if let Ok(entries) = std::fs::read_dir(bf) {
                    for entry in entries.flatten() {
                        let exe = entry.path().join("blender.exe");
                        if exe.is_file() {
                            found.push((entry.file_name().to_string_lossy().into_owned(), exe));
                        }
                    }
                }
            }
        }
        found.sort_by(|a, b| b.0.cmp(&a.0));
        if let Some((_, exe)) = found.into_iter().next() {
            return Some(exe.to_string_lossy().into_owned());
        }
    }
    None
}

fn blender_bin() -> String {
    find_blender_executable().unwrap_or_else(|| "blender".into())
}

struct Worker {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    _script_dir: PathBuf,
}

impl Worker {
    fn spawn() -> Result<Self, String> {
        let worker_id = GLOBAL_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = shm_dir().join(format!("ec_bl_worker_{}_{worker_id}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create blender worker dir: {e}"))?;
        std::fs::write(dir.join("ec_blender_core.py"), WORKER_CORE_PY).map_err(|e| format!("cannot write core script: {e}"))?;
        let main_py = dir.join("ec_blender_worker.py");
        std::fs::write(&main_py, WORKER_MAIN_PY).map_err(|e| format!("cannot write worker script: {e}"))?;

        let mut child = Command::new(blender_bin())
            .args(["--background", "--factory-startup", "--python"])
            .arg(&main_py)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot spawn blender: {e}"))?;

        let stdin = child.stdin.take().ok_or_else(|| "missing blender stdin".to_string())?;
        let stdout = BufReader::new(child.stdout.take().ok_or_else(|| "missing blender stdout".to_string())?);
        let mut w = Self { child, stdin, stdout, _script_dir: dir };
        let ready = w.read_reply()?;
        if !ready.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            return Err(format!("blender worker failed to start: {ready}"));
        }
        Ok(w)
    }

    fn read_reply(&mut self) -> Result<Value, String> {
        let mut line = String::new();
        loop {
            line.clear();
            let n = self.stdout.read_line(&mut line).map_err(|e| format!("blender stdout error: {e}"))?;
            if n == 0 {
                return Err("blender worker exited unexpectedly".into());
            }
            if let Some(json_str) = line.strip_prefix(REPLY_PREFIX) {
                return serde_json::from_str(json_str.trim()).map_err(|e| format!("invalid blender JSON: {e}"));
            }
        }
    }

    fn request(&mut self, payload: &Value) -> Result<Value, String> {
        let mut encoded = serde_json::to_vec(payload).map_err(|e| format!("cannot encode blender request: {e}"))?;
        encoded.push(b'\n');
        self.stdin.write_all(&encoded).map_err(|e| format!("cannot write to blender worker: {e}"))?;
        self.stdin.flush().map_err(|e| format!("cannot flush blender worker: {e}"))?;
        self.read_reply()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = writeln!(self.stdin, "{{\"op\":\"shutdown\"}}");
        let _ = self.stdin.flush();
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self._script_dir);
    }
}

struct RenderState {
    worker: Option<Worker>,
    tex_cache: HashMap<u64, (u64, PathBuf)>,
    env_tex_cache: Option<(u64, PathBuf)>,
}

struct WatchState {
    watched_blends: HashMap<u64, String>,
    file_stamps: HashMap<String, FileMeta>,
    /// GUI Blender processes spawned by `open_live_gui`; never killed on Drop so users keep edits.
    live_procs: HashMap<u64, Child>,
    live_status: HashMap<u64, BlenderLiveStatus>,
    live_last_rev: HashMap<u64, (u64, u64)>,
    live_snapshots: HashMap<u64, PathBuf>,
    pending_updates: Vec<BlenderLiveUpdate>,
    watcher_started: bool,
}

struct SharedState {
    cache_stamp: AtomicU64,
    stop_watcher: AtomicBool,
    watch: Mutex<WatchState>,
}

/// Dual-mode Blender backend shared by `HostFootage`.
pub struct BlenderBridge {
    render: Mutex<RenderState>,
    shared: Arc<SharedState>,
    bridge_id: u64,
}

impl Default for BlenderBridge {
    fn default() -> Self {
        Self {
            render: Mutex::new(RenderState { worker: None, tex_cache: HashMap::new(), env_tex_cache: None }),
            shared: Arc::new(SharedState {
                cache_stamp: AtomicU64::new(0),
                stop_watcher: AtomicBool::new(false),
                watch: Mutex::new(WatchState {
                    watched_blends: HashMap::new(),
                    file_stamps: HashMap::new(),
                    live_procs: HashMap::new(),
                    live_status: HashMap::new(),
                    live_last_rev: HashMap::new(),
                    live_snapshots: HashMap::new(),
                    pending_updates: Vec::new(),
                    watcher_started: false,
                }),
            }),
            bridge_id: GLOBAL_SEQ.fetch_add(1, Ordering::Relaxed),
        }
    }
}

impl Drop for BlenderBridge {
    fn drop(&mut self) {
        self.shared.stop_watcher.store(true, Ordering::Relaxed);
        if let Ok(mut st) = self.render.lock() {
            for (_, (_, path)) in st.tex_cache.drain() {
                let _ = std::fs::remove_file(path);
            }
            if let Some((_, p)) = st.env_tex_cache.take() {
                let _ = std::fs::remove_file(p);
            }
            st.worker = None;
        }
    }
}

fn file_meta(path: &str) -> FileMeta {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()))
}

fn write_raw_rgba(path: &Path, img: &Image) -> Result<(), String> {
    let mut bytes = Vec::with_capacity(img.data.len() * 16);
    for px in &img.data {
        for c in px {
            bytes.extend_from_slice(&c.to_le_bytes());
        }
    }
    std::fs::write(path, bytes).map_err(|e| format!("cannot write card texture {}: {e}", path.display()))
}

fn read_exr_rgba(path: &Path, expected_w: u32, expected_h: u32) -> Result<Image, String> {
    let img = exr::prelude::read_first_rgba_layer_from_file(
        path,
        |resolution, _| {
            let (w, h) = (resolution.width() as u32, resolution.height() as u32);
            Image::new(w, h)
        },
        |dst, pos, (r, g, b, a): (f32, f32, f32, f32)| {
            if pos.x() < dst.width as usize && pos.y() < dst.height as usize {
                let idx = pos.y() * dst.width as usize + pos.x();
                dst.data[idx] = [r, g, b, a];
            }
        },
    )
    .map_err(|e| format!("cannot decode blender EXR {}: {e}", path.display()))?;
    let layer = img.layer_data.channel_data.pixels;
    if layer.width == expected_w && layer.height == expected_h {
        Ok(layer)
    } else {
        Err(format!("blender EXR size mismatch: got {}x{}, expected {expected_w}x{expected_h}", layer.width, layer.height))
    }
}

fn exchange_live_json<S: std::io::Read + std::io::Write>(stream: &mut S, payload: &Value) -> Option<Value> {
    let mut bytes = serde_json::to_vec(payload).ok()?;
    bytes.push(b'\n');
    stream.write_all(&bytes).ok()?;
    stream.flush().ok()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader.read_line(&mut line).ok()?;
    if n == 0 {
        return None;
    }
    serde_json::from_str(line.trim()).ok()
}

fn try_live_tcp_timeout(addr: SocketAddr, token: Option<&str>, info_path: Option<&Path>, payload: &Value, read_timeout: Duration) -> Option<Value> {
    let mut stream = match TcpStream::connect_timeout(&addr, Duration::from_millis(400)) {
        Ok(s) => s,
        Err(e) => {
            if e.kind() == std::io::ErrorKind::ConnectionRefused
                && let Some(p) = info_path
            {
                log::info!("blender3d: removing stale live info file {}", p.display());
                let _ = std::fs::remove_file(p);
            }
            return None;
        }
    };
    let _ = stream.set_read_timeout(Some(read_timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    if let Some(tok) = token {
        let mut with_token = payload.clone();
        if let Some(obj) = with_token.as_object_mut() {
            obj.insert("auth_token".into(), Value::String(tok.to_string()));
        }
        exchange_live_json(&mut stream, &with_token)
    } else {
        exchange_live_json(&mut stream, payload)
    }
}

#[cfg(test)]
fn try_live_tcp(addr: SocketAddr, token: Option<&str>, payload: &Value) -> Option<Value> {
    try_live_tcp_timeout(addr, token, None, payload, Duration::from_secs(60))
}

fn try_live_endpoint(endpoint: &LiveEndpoint, payload: &Value, read_timeout: Duration) -> Option<Value> {
    match endpoint {
        #[cfg(unix)]
        LiveEndpoint::Unix(sock_path) => {
            if !sock_path.exists() {
                return None;
            }
            let mut stream = match UnixStream::connect(sock_path) {
                Ok(s) => s,
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::ConnectionRefused && std::fs::symlink_metadata(sock_path).is_ok_and(|m| m.file_type().is_socket()) {
                        log::info!("blender3d: removing stale live socket {}", sock_path.display());
                        let _ = std::fs::remove_file(sock_path);
                    }
                    return None;
                }
            };
            let _ = stream.set_read_timeout(Some(read_timeout));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            exchange_live_json(&mut stream, payload)
        }
        LiveEndpoint::Tcp { addr, token, info_path } => try_live_tcp_timeout(*addr, token.as_deref(), info_path.as_deref(), payload, read_timeout),
    }
}

fn try_live_for_layer(layer_id: Option<u64>, payload: &Value, read_timeout: Duration) -> Option<(Value, String)> {
    if let Some(lid) = layer_id
        && let Some(ep) = layer_live_endpoint(lid)
        && let Some(reply) = try_live_endpoint(&ep, payload, read_timeout)
    {
        return Some((reply, ep.label()));
    }
    if let Some(ep) = live_endpoint()
        && let Some(reply) = try_live_endpoint(&ep, payload, read_timeout)
    {
        return Some((reply, ep.label()));
    }
    None
}

fn custom_props_to_json(props: &BTreeMap<String, BlenderCustomValue>) -> Value {
    let mut map = serde_json::Map::new();
    for (k, v) in props {
        let jv = match v {
            BlenderCustomValue::Float(x) => json!({"kind": "float", "value": x}),
            BlenderCustomValue::Int(x) => json!({"kind": "int", "value": x}),
            BlenderCustomValue::Bool(x) => json!({"kind": "bool", "value": x}),
            BlenderCustomValue::Vec3(x) => json!({"kind": "vec3", "value": x}),
            BlenderCustomValue::Color(x) => json!({"kind": "color", "value": x}),
            BlenderCustomValue::Str(x) => json!({"kind": "string", "value": x}),
        };
        map.insert(k.clone(), jv);
    }
    Value::Object(map)
}

fn parse_custom_prop_descs(reply: &Value) -> Result<(String, Vec<BlenderCustomPropDesc>), String> {
    if !reply.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        return Err(format!("blender inspect_props failed: {reply}"));
    }
    let object = reply.get("object").and_then(Value::as_str).unwrap_or("").to_string();
    let mut out = Vec::new();
    if let Some(items) = reply.get("props").and_then(Value::as_array) {
        for item in items {
            let Some(name) = item.get("name").and_then(Value::as_str) else { continue };
            let kind = item.get("kind").and_then(Value::as_str).unwrap_or("float");
            let val_node = item.get("value");
            let value = match kind {
                "bool" => BlenderCustomValue::Bool(val_node.and_then(Value::as_bool).unwrap_or(false)),
                "int" => BlenderCustomValue::Int(val_node.and_then(Value::as_i64).unwrap_or(0)),
                "float" => BlenderCustomValue::Float(val_node.and_then(Value::as_f64).unwrap_or(0.0)),
                "string" => BlenderCustomValue::Str(val_node.and_then(Value::as_str).unwrap_or("").to_string()),
                "vec3" => {
                    let Some(arr) = val_node.and_then(Value::as_array) else { continue };
                    if arr.len() < 3 {
                        continue;
                    }
                    BlenderCustomValue::Vec3([arr[0].as_f64().unwrap_or(0.0), arr[1].as_f64().unwrap_or(0.0), arr[2].as_f64().unwrap_or(0.0)])
                }
                "color" => {
                    let Some(arr) = val_node.and_then(Value::as_array) else { continue };
                    if arr.len() < 3 {
                        continue;
                    }
                    BlenderCustomValue::Color([
                        arr[0].as_f64().unwrap_or(0.0),
                        arr[1].as_f64().unwrap_or(0.0),
                        arr[2].as_f64().unwrap_or(0.0),
                        arr.get(3).and_then(Value::as_f64).unwrap_or(1.0),
                    ])
                }
                _ => continue,
            };
            out.push(BlenderCustomPropDesc {
                name: name.to_string(),
                kind: kind.to_string(),
                value,
                min: item.get("min").and_then(Value::as_f64),
                max: item.get("max").and_then(Value::as_f64),
                soft_min: item.get("soft_min").and_then(Value::as_f64),
                soft_max: item.get("soft_max").and_then(Value::as_f64),
            });
        }
    }
    Ok((object, out))
}

fn parse_matrix_4x4(v: &Value) -> Option<[[f64; 4]; 4]> {
    let rows = v.as_array()?;
    if rows.len() != 4 {
        return None;
    }
    let mut out = [[0.0f64; 4]; 4];
    for (r, row) in rows.iter().enumerate() {
        let cols = row.as_array()?;
        if cols.len() != 4 {
            return None;
        }
        for (c, cell) in cols.iter().enumerate() {
            out[r][c] = cell.as_f64()?;
        }
    }
    Some(out)
}

fn blend_layer_to_json(l: &effectcraft_engine::render::three_d::blender::BlenderSceneLayer) -> Value {
    blend_layer_to_json_with_path(l, None)
}

fn blend_layer_to_json_with_path(l: &effectcraft_engine::render::three_d::blender::BlenderSceneLayer, blend_path_override: Option<&Path>) -> Value {
    let mode_str = match l.transform_mode {
        BlenderTransformMode::InverseCamera => "InverseCamera",
        BlenderTransformMode::TransformObject => "TransformObject",
    };
    let effective_path = blend_path_override.map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| l.blend_path.clone());
    json!({
        "layer_id": l.layer_id,
        "name": l.name,
        "blend_path": effective_path,
        "world_matrix_ec": l.world_matrix_ec,
        "time_sec": l.time_sec,
        "scene_name": l.scene_name,
        "collection": l.collection,
        "transform_mode": mode_str,
        "transform_target": l.transform_target,
        "control_object": l.control_object,
        "custom_props": custom_props_to_json(&l.custom_props),
    })
}

fn ensure_watcher_started(shared: &Arc<SharedState>) {
    let Ok(mut ws) = shared.watch.lock() else { return };
    if ws.watcher_started {
        return;
    }
    ws.watcher_started = true;
    drop(ws);

    let state = Arc::clone(shared);
    let _ = std::thread::Builder::new().name("ec-blender-watch".into()).spawn(move || {
        let status_payload = json!({"op": "status"});
        let poll_timeout = Duration::from_millis(800);
        while !state.stop_watcher.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(150));
            if state.stop_watcher.load(Ordering::Relaxed) {
                break;
            }
            let (layer_ids, paths): (Vec<u64>, Vec<String>) = match state.watch.lock() {
                Ok(mut ws) => {
                    // Reap exited GUI Blender processes so launching flag clears cleanly.
                    ws.live_procs.retain(|_, ch| matches!(ch.try_wait(), Ok(None)));
                    let mut ids: Vec<u64> = ws.watched_blends.keys().copied().collect();
                    for &lid in ws.live_procs.keys() {
                        if !ids.contains(&lid) {
                            ids.push(lid);
                        }
                    }
                    let ps: Vec<String> = ws.watched_blends.values().cloned().collect();
                    (ids, ps)
                }
                Err(_) => continue,
            };

            let mut bumped = false;
            // 1) Check .blend file metadata (size + mtime).
            let mut next_stamps = HashMap::with_capacity(paths.len());
            for p in &paths {
                next_stamps.insert(p.clone(), file_meta(p));
            }
            if let Ok(mut ws) = state.watch.lock() {
                for (p, meta) in next_stamps {
                    if let Some(prev) = ws.file_stamps.get(&p)
                        && *prev != meta
                    {
                        bumped = true;
                    }
                    ws.file_stamps.insert(p, meta);
                }
                ws.file_stamps.retain(|k, _| paths.iter().any(|p| p == k));
            }

            // 2) Poll lightweight status for each watched / live layer.
            for lid in layer_ids {
                let probe = try_live_for_layer(Some(lid), &status_payload, poll_timeout);
                if let Ok(mut ws) = state.watch.lock() {
                    let launching = ws.live_procs.contains_key(&lid);
                    let prev_connected = ws.live_status.get(&lid).is_some_and(|s| s.connected);
                    if let Some((reply, endpoint)) = probe {
                        let rev = reply.get("revision").and_then(Value::as_u64).unwrap_or(0);
                        let t_rev = reply.get("transform_rev").and_then(Value::as_u64).unwrap_or(0);
                        let mat = reply.get("transform_matrix_bl").and_then(parse_matrix_4x4);
                        let snap = reply.get("snapshot_path").and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from);
                        match snap {
                            Some(p) => {
                                if ws.live_snapshots.get(&lid) != Some(&p) {
                                    ws.live_snapshots.insert(lid, p);
                                    bumped = true;
                                }
                            }
                            None => {
                                if ws.live_snapshots.remove(&lid).is_some() {
                                    bumped = true;
                                }
                            }
                        }
                        ws.live_status.insert(lid, BlenderLiveStatus { connected: true, launching: false, revision: rev, endpoint });
                        let (prev_rev, prev_t_rev) = ws.live_last_rev.get(&lid).copied().unwrap_or((rev, t_rev));
                        if !prev_connected || rev != prev_rev {
                            bumped = true;
                        }
                        if t_rev != prev_t_rev {
                            ws.pending_updates.push(BlenderLiveUpdate { layer_id: lid, revision: rev, transform_rev: t_rev, transform_matrix_bl: mat });
                            bumped = true;
                        }
                        ws.live_last_rev.insert(lid, (rev, t_rev));
                    } else {
                        if prev_connected || ws.live_snapshots.remove(&lid).is_some() {
                            bumped = true;
                        }
                        ws.live_status.insert(lid, BlenderLiveStatus { connected: false, launching, revision: 0, endpoint: String::new() });
                        ws.live_last_rev.remove(&lid);
                    }
                }
            }

            if bumped {
                state.cache_stamp.fetch_add(1, Ordering::Relaxed);
            }
        }
    });
}

impl BlenderBridge {
    fn render_inner(&self, req: &BlenderSceneRequest) -> Result<Image, String> {
        let dir = shm_dir();
        let pid = std::process::id();
        let bid = self.bridge_id;
        let seq = GLOBAL_SEQ.fetch_add(1, Ordering::Relaxed);
        let out_path = dir.join(format!("ec_bl_out_{pid}_{seq}.exr"));
        let live_snapshots = self.shared.watch.lock().map(|ws| ws.live_snapshots.clone()).unwrap_or_default();

        // Hold the render lock across texture cache writes and the Blender render request so
        // concurrent preview threads never unlink an in-flight `.raw` texture or race on `_EC_Bridge`.
        let mut st = self.render.lock().map_err(|_| "blender bridge lock poisoned".to_string())?;
        let mut cards_json = Vec::with_capacity(req.ec_cards.len());
        for card in &req.ec_cards {
            let raw_path = match st.tex_cache.get(&card.layer_id) {
                Some((h, p)) if *h == card.content_hash && p.exists() => p.clone(),
                _ => {
                    if let Some((_, old_p)) = st.tex_cache.remove(&card.layer_id) {
                        let _ = std::fs::remove_file(old_p);
                    }
                    let p = dir.join(format!("ec_bl_tex_{pid}_{bid}_{}_{:016x}.raw", card.layer_id, card.content_hash));
                    write_raw_rgba(&p, &card.image)?;
                    st.tex_cache.insert(card.layer_id, (card.content_hash, p.clone()));
                    p
                }
            };
            cards_json.push(json!({
                "layer_id": card.layer_id,
                "name": card.name,
                "world_matrix_ec": card.world_matrix_ec,
                "bounds": card.bounds,
                "opacity": card.opacity,
                "casts_shadows": card.casts_shadows,
                "shadow_only": card.shadow_only,
                "accepts_lights": card.accepts_lights,
                "accepts_shadows": card.accepts_shadows,
                "shadow_catcher": card.shadow_catcher,
                "holdout_only": card.holdout_only,
                "content_hash": card.content_hash,
                "width": card.image.width,
                "height": card.image.height,
                "raw_path": raw_path.to_string_lossy(),
            }));
        }

        let world_json = if let Some(w) = &req.world {
            let (env_raw_path, env_width, env_height) = if let Some(img) = &w.env_image {
                let path = match &st.env_tex_cache {
                    Some((h, p)) if *h == w.env_content_hash && p.exists() => p.clone(),
                    _ => {
                        if let Some((_, old_p)) = st.env_tex_cache.take() {
                            let _ = std::fs::remove_file(old_p);
                        }
                        let p = dir.join(format!("ec_bl_env_{pid}_{bid}_{:016x}.raw", w.env_content_hash));
                        write_raw_rgba(&p, img)?;
                        st.env_tex_cache = Some((w.env_content_hash, p.clone()));
                        p
                    }
                };
                (Some(path.to_string_lossy().into_owned()), img.width, img.height)
            } else {
                (None, 0, 0)
            };
            json!({
                "has_ambient": w.has_ambient,
                "ambient_color": w.ambient_color,
                "has_env": w.has_env,
                "env_color": w.env_color,
                "env_rotation_rad": w.env_rotation_rad,
                "env_casts_shadows": w.env_casts_shadows,
                "env_content_hash": w.env_content_hash,
                "env_raw_path": env_raw_path,
                "env_width": env_width,
                "env_height": env_height,
            })
        } else {
            Value::Null
        };

        let blend_layers_json: Vec<Value> = req
            .blend_layers
            .iter()
            .map(|l| {
                let snap = live_snapshots.get(&l.layer_id).filter(|p| p.is_file()).map(PathBuf::as_path);
                blend_layer_to_json_with_path(l, snap)
            })
            .collect();
        let engine_str = match req.engine {
            BlenderEngine::Eevee => "Eevee",
            BlenderEngine::Cycles => "Cycles",
        };
        let payload = json!({
            "op": "render",
            "width": req.width,
            "height": req.height,
            "comp_width": req.comp_width,
            "comp_height": req.comp_height,
            "scale": req.scale,
            "unit_scale": req.unit_scale,
            "comp_time": req.comp_time,
            "fps": req.fps,
            "draft": req.draft,
            "engine": engine_str,
            "samples": req.samples,
            "camera": req.camera,
            "ambient_occlusion": req.ambient_occlusion,
            "ao_distance": req.ao_distance,
            "clay_mode": req.clay_mode,
            "blend_layers": blend_layers_json,
            "ec_cards": cards_json,
            "lights": req.lights,
            "world": world_json,
            "out_path": out_path.to_string_lossy(),
        });

        // Always render in the background headless worker (reading any live GUI snapshot copy)
        // so bpy.ops.render.render() never blocks the interactive Blender GUI main thread.
        if st.worker.is_none() {
            st.worker = Some(Worker::spawn()?);
        }
        let res = match st.worker.as_mut() {
            Some(w) => w.request(&payload),
            None => Err("missing blender worker".into()),
        };
        let reply = match res {
            Ok(v) => v,
            Err(e) => {
                st.worker = None;
                return Err(e);
            }
        };
        drop(st);

        if !reply.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            let _ = std::fs::remove_file(&out_path);
            return Err(format!("blender render error: {reply}"));
        }
        let img = read_exr_rgba(&out_path, req.width, req.height);
        let _ = std::fs::remove_file(&out_path);
        img
    }
}

impl BlenderBackend for BlenderBridge {
    fn render_scene(&self, req: &BlenderSceneRequest) -> Option<Image> {
        match self.render_inner(req) {
            Ok(img) => Some(img),
            Err(e) => {
                log::warn!("blender3d: {e}");
                None
            }
        }
    }

    fn register_watched_blends(&self, entries: &[(u64, String)]) {
        if entries.is_empty() {
            if let Ok(mut ws) = self.shared.watch.lock() {
                ws.watched_blends.clear();
            }
            return;
        }
        if let Ok(mut ws) = self.shared.watch.lock() {
            let next: HashMap<u64, String> = entries.iter().cloned().collect();
            if ws.watched_blends != next {
                ws.watched_blends = next;
                for (_, p) in entries {
                    ws.file_stamps.entry(p.clone()).or_insert_with(|| file_meta(p));
                }
            }
        }
        ensure_watcher_started(&self.shared);
    }

    fn cache_stamp(&self) -> u64 {
        self.shared.cache_stamp.load(Ordering::Relaxed)
    }

    fn open_live_gui(&self, layer_id: u64, blend_path: &str) -> Result<bool, String> {
        if try_live_for_layer(Some(layer_id), &json!({"op": "ping"}), Duration::from_millis(500)).is_some() {
            return Ok(false);
        }
        let bin = find_blender_executable().ok_or_else(|| "Blender executable not found (set EFFECTCRAFT_BLENDER or install Blender)".to_string())?;
        let pid = std::process::id();
        let dir = shm_dir().join(format!("ec_bl_live_{pid}_L{layer_id}"));
        std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create live addon dir: {e}"))?;
        std::fs::write(dir.join("ec_blender_core.py"), WORKER_CORE_PY).map_err(|e| format!("cannot write live core script: {e}"))?;
        let addon_py = dir.join("effectcraft_live_addon.py");
        std::fs::write(&addon_py, WORKER_LIVE_ADDON_PY).map_err(|e| format!("cannot write live addon script: {e}"))?;

        let mut cmd = Command::new(bin);
        if !blend_path.is_empty() && Path::new(blend_path).exists() {
            cmd.arg(blend_path);
        }
        cmd.arg("--python").arg(&addon_py).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());

        #[cfg(unix)]
        {
            cmd.env("EFFECTCRAFT_BLENDER_SOCKET", layer_unix_socket_path(layer_id));
        }
        #[cfg(not(unix))]
        {
            cmd.env("EFFECTCRAFT_BLENDER_LIVE_INFO", layer_live_info_path(layer_id));
        }

        let child = cmd.spawn().map_err(|e| format!("cannot launch Blender GUI: {e}"))?;
        if let Ok(mut ws) = self.shared.watch.lock() {
            ws.live_snapshots.remove(&layer_id);
            ws.live_last_rev.remove(&layer_id);
            ws.live_procs.insert(layer_id, child);
            ws.watched_blends.insert(layer_id, blend_path.to_string());
            ws.live_status.insert(layer_id, BlenderLiveStatus { connected: false, launching: true, revision: 0, endpoint: String::new() });
        }
        ensure_watcher_started(&self.shared);
        self.shared.cache_stamp.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }

    fn live_status(&self, layer_id: u64) -> BlenderLiveStatus {
        self.shared.watch.lock().ok().and_then(|ws| ws.live_status.get(&layer_id).cloned()).unwrap_or_default()
    }

    fn poll_live_updates(&self) -> Vec<BlenderLiveUpdate> {
        self.shared.watch.lock().map(|mut ws| std::mem::take(&mut ws.pending_updates)).unwrap_or_default()
    }

    fn push_live_transform(&self, req: BlenderLiveSyncRequest) {
        let payload = json!({
            "op": "sync_transform",
            "comp_width": req.comp_width,
            "comp_height": req.comp_height,
            "unit_scale": req.unit_scale,
            "comp_time": req.comp_time,
            "fps": req.fps,
            "camera": req.camera,
            "blend_layers": [blend_layer_to_json(&req.blend_layer)],
        });
        let _ = try_live_for_layer(Some(req.layer_id), &payload, Duration::from_millis(300));
    }

    fn inspect_custom_props(
        &self,
        layer_id: u64,
        blend_path: &str,
        scene_name: &str,
        control_object: &str,
    ) -> Result<(String, Vec<BlenderCustomPropDesc>), String> {
        let payload = json!({
            "op": "inspect_props",
            "blend_path": blend_path,
            "scene_name": scene_name,
            "control_object": control_object,
        });
        if let Some((live_reply, _)) = try_live_for_layer(Some(layer_id), &payload, Duration::from_secs(15)) {
            return parse_custom_prop_descs(&live_reply);
        }
        let mut st = self.render.lock().map_err(|_| "blender bridge lock poisoned".to_string())?;
        if st.worker.is_none() {
            st.worker = Some(Worker::spawn()?);
        }
        let res = match st.worker.as_mut() {
            Some(w) => w.request(&payload),
            None => Err("missing blender worker".into()),
        };
        let reply = match res {
            Ok(v) => v,
            Err(e) => {
                st.worker = None;
                return Err(e);
            }
        };
        parse_custom_prop_descs(&reply)
    }

    fn inspect_controls(&self, layer_id: u64, blend_path: &str, scene_name: &str, control_object: &str) -> Result<String, String> {
        let payload = json!({
            "op": "inspect_controls",
            "blend_path": blend_path,
            "scene_name": scene_name,
            "control_object": control_object,
        });
        let reply = if let Some((live_reply, _)) = try_live_for_layer(Some(layer_id), &payload, Duration::from_secs(15)) {
            live_reply
        } else {
            let mut st = self.render.lock().map_err(|_| "blender bridge lock poisoned".to_string())?;
            if st.worker.is_none() {
                st.worker = Some(Worker::spawn()?);
            }
            let res = match st.worker.as_mut() {
                Some(w) => w.request(&payload),
                None => Err("missing blender worker".into()),
            };
            match res {
                Ok(v) => v,
                Err(e) => {
                    st.worker = None;
                    return Err(e);
                }
            }
        };
        if !reply.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            return Err(format!("blender inspect_controls failed: {reply}"));
        }
        serde_json::to_string(&reply).map_err(|e| format!("cannot encode blender controls: {e}"))
    }
}

/// Native footage wrapper exposing [`BlenderBridge`] alongside [`effectcraft_media::MediaPool`].
pub struct HostFootage {
    pool: effectcraft_media::MediaPool,
    blender: BlenderBridge,
}

impl HostFootage {
    pub fn new(pool: effectcraft_media::MediaPool) -> Self {
        Self { pool, blender: BlenderBridge::default() }
    }
}

impl effectcraft_engine::render::FootageSource for HostFootage {
    fn frame(
        &self,
        item: effectcraft_project::ItemId,
        footage: &effectcraft_project::Footage,
        t: effectcraft_engine::time::Tick,
    ) -> Option<std::sync::Arc<Image>> {
        self.pool.frame(item, footage, t)
    }
    fn frame_at_size(
        &self,
        item: effectcraft_project::ItemId,
        footage: &effectcraft_project::Footage,
        t: effectcraft_engine::time::Tick,
        width: u32,
        height: u32,
    ) -> Option<std::sync::Arc<Image>> {
        self.pool.frame_at_size(item, footage, t, width, height)
    }
    fn frame_with(
        &self,
        item: effectcraft_project::ItemId,
        footage: &effectcraft_project::Footage,
        t: effectcraft_engine::time::Tick,
        size: Option<(u32, u32)>,
        float: effectcraft_engine::render::FloatCurve,
    ) -> Option<std::sync::Arc<Image>> {
        self.pool.frame_with(item, footage, t, size, float)
    }
    fn frame_rows(
        &self,
        item: effectcraft_project::ItemId,
        footage: &effectcraft_project::Footage,
        t: effectcraft_engine::time::Tick,
        size: Option<(u32, u32)>,
        float: effectcraft_engine::render::FloatCurve,
        rows: (i64, i64),
    ) -> Option<std::sync::Arc<Image>> {
        self.pool.frame_rows(item, footage, t, size, float, rows)
    }
    fn reads_rows(&self, footage: &effectcraft_project::Footage, t: effectcraft_engine::time::Tick) -> bool {
        self.pool.reads_rows(footage, t)
    }
    fn blender_backend(&self) -> Option<&dyn BlenderBackend> {
        Some(&self.blender)
    }
    fn frame8(
        &self,
        item: effectcraft_project::ItemId,
        footage: &effectcraft_project::Footage,
        t: effectcraft_engine::time::Tick,
        size: Option<(u32, u32)>,
        float: effectcraft_engine::render::FloatCurve,
    ) -> Option<std::sync::Arc<effectcraft_engine::render::disk_cache::Frame8>> {
        self.pool.frame8(item, footage, t, size, float)
    }
    fn audio(
        &self,
        item: effectcraft_project::ItemId,
        footage: &effectcraft_project::Footage,
        t: effectcraft_engine::time::Tick,
        frames: usize,
        rate: u32,
    ) -> Option<Vec<f32>> {
        self.pool.audio(item, footage, t, frames, rate)
    }
    fn try_audio(
        &self,
        item: effectcraft_project::ItemId,
        footage: &effectcraft_project::Footage,
        t: effectcraft_engine::time::Tick,
        frames: usize,
        rate: u32,
    ) -> Result<Option<Vec<f32>>, String> {
        self.pool.try_audio(item, footage, t, frames, rate)
    }
    fn aux(
        &self,
        item: effectcraft_project::ItemId,
        footage: &effectcraft_project::Footage,
        t: effectcraft_engine::time::Tick,
    ) -> Option<std::sync::Arc<effectcraft_engine::raster::AuxChannels>> {
        self.pool.aux(item, footage, t)
    }
    fn aux_for(
        &self,
        item: effectcraft_project::ItemId,
        footage: &effectcraft_project::Footage,
        t: effectcraft_engine::time::Tick,
        need: &effectcraft_engine::raster::channels3d::AuxNeed,
    ) -> Option<std::sync::Arc<effectcraft_engine::raster::AuxChannels>> {
        self.pool.aux_for(item, footage, t, need)
    }
    fn aux_names(
        &self,
        item: effectcraft_project::ItemId,
        footage: &effectcraft_project::Footage,
        t: effectcraft_engine::time::Tick,
    ) -> Option<std::sync::Arc<effectcraft_engine::raster::AuxChannels>> {
        self.pool.aux_names(item, footage, t)
    }
    fn set_aux_footage(&self, paths: &[String]) {
        self.pool.set_aux_footage(paths);
    }
    fn set_aux_needs(&self, needs: &[(String, effectcraft_engine::raster::channels3d::AuxNeed)]) {
        self.pool.set_aux_needs(needs);
    }
    fn set_disk_cache(&self, cache: Option<std::sync::Arc<effectcraft_engine::render::disk_cache::DiskCache>>) {
        self.pool.set_disk_cache(cache);
    }
    fn set_localizer(&self, config: Option<effectcraft_engine::render::LocalizeConfig>) {
        self.pool.set_localizer(config);
    }
    fn localize_status(&self) -> Option<effectcraft_engine::render::LocalizeReport> {
        self.pool.localize_status()
    }
    fn model(&self, item: effectcraft_project::ItemId, footage: &effectcraft_project::Footage) -> Option<std::sync::Arc<effectcraft_model::Model>> {
        self.pool.model(item, footage)
    }
    fn set_cache_budget(&self, bytes: usize) {
        self.pool.set_cache_budget(bytes);
    }
    fn purge(&self) {
        self.pool.purge();
    }
    fn forget(&self, path: &str) {
        self.pool.forget(path);
    }
    fn set_conform_folder(&self, folder: Option<PathBuf>) {
        self.pool.set_conform_folder(folder);
    }
    fn cache_budget(&self) -> Option<usize> {
        self.pool.cache_budget()
    }
    fn vector_frame(&self, item: effectcraft_project::ItemId, footage: &effectcraft_project::Footage, scale: f64) -> Option<std::sync::Arc<Image>> {
        self.pool.vector_frame(item, footage, scale)
    }
    fn cancellable(&self, cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>, f: &mut dyn FnMut()) {
        self.pool.cancellable(cancel, f);
    }
    fn called_off(&self) -> bool {
        self.pool.called_off()
    }
    fn recording(&self, reads: &effectcraft_engine::render::reads::ReadLog, f: &mut dyn FnMut()) {
        self.pool.recording(reads, f);
    }
    fn clock_problem(&self, footage: &effectcraft_project::Footage) -> Option<String> {
        self.pool.clock_problem(footage)
    }
    fn problem(&self, footage: &effectcraft_project::Footage) -> Option<String> {
        self.pool.problem(footage)
    }
    fn render_problem(&self, footage: &effectcraft_project::Footage, usage: effectcraft_engine::render::RenderRead) -> Option<String> {
        self.pool.render_problem(footage, usage)
    }
    fn item_problem(&self, item: &effectcraft_project::Item) -> Option<String> {
        self.pool.item_problem(item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn parse_loopback_tcp_accepts_loopback_and_rejects_public() -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(parse_loopback_tcp("127.0.0.1:19877"), Some("127.0.0.1:19877".parse()?));
        assert_eq!(parse_loopback_tcp("tcp://127.0.0.1:19878"), Some("127.0.0.1:19878".parse()?));
        assert_eq!(parse_loopback_tcp("tcp://[::1]:19879"), Some("[::1]:19879".parse()?));
        assert_eq!(parse_loopback_tcp("0.0.0.0:19877"), None);
        assert_eq!(parse_loopback_tcp("tcp://8.8.8.8:19877"), None);
        assert_eq!(parse_loopback_tcp("/tmp/effectcraft.sock"), None);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn parse_uid_reads_proc_status_line() {
        let sample = "Name:\teffectcraft\nState:\tR (running)\nUid:\t1000\t1000\t1000\t1000\n";
        assert_eq!(parse_uid_from_proc_status(sample), Some(1000));
        assert_eq!(parse_uid_from_proc_status("Name:\tx\n"), None);
    }

    #[test]
    fn live_tcp_roundtrip_passes_auth_token() -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let server = std::thread::spawn(move || -> Result<(), String> {
            let (mut conn, _) = listener.accept().map_err(|e| e.to_string())?;
            let mut line = String::new();
            BufReader::new(&mut conn).read_line(&mut line).map_err(|e| e.to_string())?;
            let req: Value = serde_json::from_str(line.trim()).map_err(|e| e.to_string())?;
            let ok = req.get("auth_token").and_then(Value::as_str) == Some("secret-tok");
            let reply = json!({ "ok": ok, "echo": req.get("op") });
            writeln!(conn, "{reply}").map_err(|e| e.to_string())?;
            conn.flush().map_err(|e| e.to_string())?;
            Ok(())
        });

        let payload = json!({ "op": "ping" });
        let reply = try_live_tcp(addr, Some("secret-tok"), &payload).ok_or("missing live tcp reply")?;
        let server_res = server.join().map_err(|_| "server thread panicked")?;
        server_res?;
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["echo"], "ping");
        Ok(())
    }

    #[test]
    fn read_live_info_loads_loopback_endpoint_and_token() -> Result<(), Box<dyn std::error::Error>> {
        let path = std::env::temp_dir().join(format!("ec_bl_info_test_{}.json", std::process::id()));
        std::fs::write(&path, r#"{"host":"127.0.0.1","port":19881,"token":"abc"}"#)?;
        let parsed = read_live_info(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(parsed, Some(LiveEndpoint::Tcp { addr: "127.0.0.1:19881".parse()?, token: Some("abc".into()), info_path: Some(path) }));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn stale_unix_socket_is_removed_on_connection_refused() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::TempDir::new()?;
        let sock_path = dir.path().join("stale_live.sock");
        {
            let _listener = std::os::unix::net::UnixListener::bind(&sock_path)?;
        }
        assert!(sock_path.exists());
        let ep = LiveEndpoint::Unix(sock_path.clone());
        let res = try_live_endpoint(&ep, &json!({"op": "ping"}), Duration::from_millis(200));
        assert!(res.is_none());
        assert!(!sock_path.exists(), "dead unix socket must be removed on ECONNREFUSED");

        // Regular non-socket files must never be deleted.
        let regular_path = dir.path().join("not_a_socket.sock");
        std::fs::write(&regular_path, b"keep-me")?;
        let ep_reg = LiveEndpoint::Unix(regular_path.clone());
        assert!(try_live_endpoint(&ep_reg, &json!({"op": "ping"}), Duration::from_millis(200)).is_none());
        assert!(regular_path.exists(), "regular file must not be removed");
        Ok(())
    }

    #[test]
    fn blend_layer_json_uses_snapshot_override_when_provided() {
        let layer = effectcraft_engine::render::three_d::blender::BlenderSceneLayer {
            layer_id: 7,
            name: "Hero".into(),
            blend_path: "/orig/hero.blend".into(),
            world_matrix_ec: [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]],
            time_sec: 0.5,
            scene_name: String::new(),
            collection: String::new(),
            transform_mode: BlenderTransformMode::InverseCamera,
            transform_target: String::new(),
            control_object: String::new(),
            custom_props: BTreeMap::new(),
        };
        let orig = blend_layer_to_json_with_path(&layer, None);
        assert_eq!(orig["blend_path"].as_str(), Some("/orig/hero.blend"));
        let overridden = blend_layer_to_json_with_path(&layer, Some(Path::new("/dev/shm/ec_bl_snap_1_r2.blend")));
        assert_eq!(overridden["blend_path"].as_str(), Some("/dev/shm/ec_bl_snap_1_r2.blend"));
    }
}
