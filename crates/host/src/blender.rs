//! Native dual-mode Blender 3D rendering backend.
//!
//! - **Live Link mode**: tries a dedicated local endpoint served by
//!   `tools/blender-bridge/effectcraft_live_addon.py` inside an open, unsaved
//!   Blender GUI session (never touches port 9877):
//!   - Linux / macOS: Unix Domain Socket at `/tmp/effectcraft-blender-live-<uid>.sock`
//!   - Windows: authenticated `127.0.0.1` loopback TCP discovered via
//!     `%TEMP%\effectcraft-blender-live.json`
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

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;
#[cfg(unix)]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use effectcraft_engine::render::Image;
use effectcraft_engine::render::three_d::blender::{BlenderBackend, BlenderEngine, BlenderSceneRequest};
use serde_json::{Value, json};

const WORKER_CORE_PY: &str = include_str!("../../../tools/blender-bridge/ec_blender_core.py");
const WORKER_MAIN_PY: &str = include_str!("../../../tools/blender-bridge/ec_blender_worker.py");
const REPLY_PREFIX: &str = "@ec-bl ";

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
    },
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
        // macOS and other Unix platforms without `/proc/self/status`: query `id -u` safely.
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

#[cfg(any(not(unix), test))]
fn read_live_info(path: &Path) -> Option<LiveEndpoint> {
    let raw = std::fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let host = val.get("host").and_then(Value::as_str).unwrap_or("127.0.0.1");
    let port = val.get("port").and_then(Value::as_u64).and_then(|p| u16::try_from(p).ok())?;
    let addr = parse_loopback_tcp(&format!("{host}:{port}"))?;
    let token = val.get("token").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    Some(LiveEndpoint::Tcp { addr, token })
}

fn live_endpoint() -> Option<LiveEndpoint> {
    if let Ok(custom) = std::env::var("EFFECTCRAFT_BLENDER_SOCKET") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            if let Some(addr) = parse_loopback_tcp(trimmed) {
                let token = std::env::var("EFFECTCRAFT_BLENDER_TOKEN").ok().filter(|s| !s.is_empty());
                return Some(LiveEndpoint::Tcp { addr, token });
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
        let dir = shm_dir().join(format!("ec_bl_worker_{}", std::process::id()));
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

struct BridgeState {
    worker: Option<Worker>,
    tex_cache: HashMap<u64, (u64, PathBuf)>,
}

/// Dual-mode Blender backend shared by `HostFootage`.
pub struct BlenderBridge {
    state: Mutex<BridgeState>,
    seq: AtomicU64,
}

impl Default for BlenderBridge {
    fn default() -> Self {
        Self { state: Mutex::new(BridgeState { worker: None, tex_cache: HashMap::new() }), seq: AtomicU64::new(1) }
    }
}

impl Drop for BlenderBridge {
    fn drop(&mut self) {
        if let Ok(mut st) = self.state.lock() {
            for (_, (_, path)) in st.tex_cache.drain() {
                let _ = std::fs::remove_file(path);
            }
            st.worker = None;
        }
    }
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

fn try_live_tcp(addr: SocketAddr, token: Option<&str>, payload: &Value) -> Option<Value> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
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

fn try_live_link(payload: &Value) -> Option<Value> {
    let endpoint = live_endpoint()?;
    match endpoint {
        #[cfg(unix)]
        LiveEndpoint::Unix(sock_path) => {
            if !sock_path.exists() {
                return None;
            }
            let mut stream = UnixStream::connect(&sock_path).ok()?;
            let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
            exchange_live_json(&mut stream, payload)
        }
        LiveEndpoint::Tcp { addr, token } => try_live_tcp(addr, token.as_deref(), payload),
    }
}

impl BlenderBridge {
    fn render_inner(&self, req: &BlenderSceneRequest) -> Result<Image, String> {
        let dir = shm_dir();
        let pid = std::process::id();
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let out_path = dir.join(format!("ec_bl_out_{pid}_{seq}.exr"));

        // Hold the lock across texture cache writes and the Blender render request so concurrent
        // preview threads never unlink an in-flight `.raw` texture or race on `_EC_Bridge`.
        let mut st = self.state.lock().map_err(|_| "blender bridge lock poisoned".to_string())?;
        let mut cards_json = Vec::with_capacity(req.ec_cards.len());
        for card in &req.ec_cards {
            let raw_path = match st.tex_cache.get(&card.layer_id) {
                Some((h, p)) if *h == card.content_hash && p.exists() => p.clone(),
                _ => {
                    if let Some((_, old_p)) = st.tex_cache.remove(&card.layer_id) {
                        let _ = std::fs::remove_file(old_p);
                    }
                    let p = dir.join(format!("ec_bl_tex_{pid}_{}_{:016x}.raw", card.layer_id, card.content_hash));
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
                "accepts_lights": card.accepts_lights,
                "accepts_shadows": card.accepts_shadows,
                "holdout_only": card.holdout_only,
                "content_hash": card.content_hash,
                "width": card.image.width,
                "height": card.image.height,
                "raw_path": raw_path.to_string_lossy(),
            }));
        }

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
            "blend_layers": req.blend_layers,
            "ec_cards": cards_json,
            "lights": req.lights,
            "out_path": out_path.to_string_lossy(),
        });

        let reply = if let Some(live_reply) = try_live_link(&payload) {
            live_reply
        } else {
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
        assert_eq!(parsed, Some(LiveEndpoint::Tcp { addr: "127.0.0.1:19881".parse()?, token: Some("abc".into()) }));
        Ok(())
    }
}
