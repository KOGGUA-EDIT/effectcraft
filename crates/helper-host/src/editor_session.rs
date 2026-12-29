//! Per-session IPC channel and shared frame exchange for standalone external editors.
//!
//! Each external editor window launched via [`crate::protocol::Request::OpenEditor`] receives its
//! own IPC endpoint and its own [`SessionExchange`] file (backed by [`crate::frames::Exchange`]),
//! completely separate from the helper's main stdin/stdout render pipe and `try_take_turn` lock.
//!
//! Control messages are newline-delimited JSON objects without the `@ec-helper ` prefix. Pixels
//! never travel over the socket: they are written as premultiplied RGBA `f32` frames into the
//! session exchange file and referenced by [`ImageRef`].
//!
//! Windowing note: external editors run as normal independent top-level OS windows. Under Linux
//! Wayland, cross-process modal parenting equivalent to Windows HWND `SetParent` is not reliably
//! available, and [`HostToEditor::Focus`] is best-effort.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(not(unix))]
use std::net::TcpListener;
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use effectcraft_effects::plugin::UiParamUpdate;
use serde::{Deserialize, Serialize};

use crate::frames::Exchange;
use crate::protocol::{ImageRef, MAX_LINE, hex_encode};

static SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

const ACCEPT_POLL: Duration = Duration::from_millis(10);
const AUTH_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_millis(500);

/// Generate a process-unique external editor session id.
pub fn generate_session_id() -> String {
    format!("ed-{}-{}", std::process::id(), SESSION_SEQ.fetch_add(1, Ordering::Relaxed))
}

/// Generate a 32-character lowercase hex authentication token for one editor session.
pub fn generate_auth_token() -> String {
    let mut bytes = [0u8; 16];
    #[cfg(unix)]
    let filled = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)).is_ok();
    #[cfg(not(unix))]
    let filled = false;
    if !filled {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let pid = std::process::id();
        let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
        for (i, chunk) in bytes.chunks_mut(8).enumerate() {
            let mut h = RandomState::new().build_hasher();
            h.write_u128(nanos);
            h.write_u32(pid);
            h.write_u64(seq);
            h.write_usize(i);
            chunk.copy_from_slice(&h.finish().to_le_bytes());
        }
    }
    hex_encode(&bytes)
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Control messages sent from an external editor window to EffectCraft.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EditorToHost {
    Hello {
        session_id: String,
        auth_token: String,
    },
    RequestFrame {
        #[serde(default)]
        time: Option<f64>,
        #[serde(default)]
        max_dim: Option<u32>,
    },
    PreviewParams {
        #[serde(default, alias = "setParams")]
        set_params: Vec<UiParamUpdate>,
        #[serde(default, alias = "mergeKey")]
        merge_key: Option<String>,
    },
    Commit {
        #[serde(default, alias = "setParams")]
        set_params: Vec<UiParamUpdate>,
    },
    Cancel {},
    Closed {},
}

/// Control messages sent from EffectCraft to an external editor window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HostToEditor {
    FrameReady {
        time: f64,
        image: ImageRef,
        layer_size: [f64; 2],
        comp_size: [f64; 2],
    },
    FrameError {
        message: String,
    },
    ParamsChanged {
        time: f64,
        state: String,
        flat: Vec<f64>,
        #[serde(default)]
        texts: Vec<String>,
    },
    Focus {},
    Close {},
}

/// Events delivered from an [`EditorEndpoint`]'s background listener thread to the host UI.
#[derive(Clone, Debug)]
pub enum EditorEvent {
    Connected,
    Message(EditorToHost),
    Disconnected(Option<String>),
}

/// Per-session frame exchange file wrapping [`Exchange`] with ping-pong non-overlapping offsets.
///
/// Unlike the helper's main render exchange, the file name stays on disk for the lifetime of the
/// session so the external editor can open `exchange_path` asynchronously or per-frame; dropping
/// [`SessionExchange`] removes it automatically.
pub struct SessionExchange {
    exchange: Exchange,
    last_range: Option<(u64, u64)>,
    closed: bool,
}

impl SessionExchange {
    pub fn create() -> std::io::Result<Self> {
        Ok(Self { exchange: Exchange::create()?, last_range: None, closed: false })
    }

    pub fn path(&self) -> &Path {
        self.exchange.path()
    }

    /// Prevent further writes and unlink the exchange file immediately on Unix (on non-Unix the
    /// file is removed when the last handle drops).
    pub fn cleanup(&mut self) {
        self.closed = true;
        self.exchange.unlink();
    }

    /// Write a premultiplied RGBA `f32` frame into a non-overlapping 64-byte-aligned slot so a
    /// reader still accessing the previous frame is not overwritten mid-read.
    pub fn write_frame(&mut self, width: u32, height: u32, origin: [f64; 2], scale: f64, pixels: &[[f32; 4]]) -> Result<ImageRef, String> {
        if self.closed {
            return Err("editor session closed".into());
        }
        if width == 0 || height == 0 {
            return Err(format!("invalid frame size {width}×{height}"));
        }
        let probe = ImageRef { offset: 0, width, height, origin, scale };
        if probe.pixels() != Some(pixels.len()) {
            return Err(format!("image is {width}×{height} but has {} pixels", pixels.len()));
        }
        let bytes = probe.bytes().ok_or_else(|| format!("image {width}×{height} is too large"))?;
        let aligned = bytes.div_ceil(64).saturating_mul(64);
        let offset = match self.last_range {
            Some((prev_start, _)) if prev_start >= aligned => 0,
            Some((_, prev_end)) => prev_end,
            None => 0,
        };
        let end = offset.checked_add(aligned).ok_or_else(|| "session exchange file too large".to_string())?;
        let img_ref = ImageRef { offset, width, height, origin, scale };
        self.exchange.write(&img_ref, pixels)?;
        let keep = self.last_range.map_or(end, |(_, prev_end)| prev_end.max(end));
        self.exchange.truncate(keep);
        self.last_range = Some((offset, end));
        Ok(img_ref)
    }
}

enum IpcStream {
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
    Tcp(TcpStream),
}

impl IpcStream {
    fn try_clone(&self) -> std::io::Result<Self> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => Ok(Self::Unix(s.try_clone()?)),
            Self::Tcp(s) => Ok(Self::Tcp(s.try_clone()?)),
        }
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.set_read_timeout(timeout),
            Self::Tcp(s) => s.set_read_timeout(timeout),
        }
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.set_write_timeout(timeout),
            Self::Tcp(s) => s.set_write_timeout(timeout),
        }
    }

    fn shutdown(&self, how: Shutdown) {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => {
                let _ = s.shutdown(how);
            }
            Self::Tcp(s) => {
                let _ = s.shutdown(how);
            }
        }
    }
}

impl Read for IpcStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
            Self::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for IpcStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
            Self::Tcp(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
            Self::Tcp(s) => s.flush(),
        }
    }
}

enum IpcListener {
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixListener),
    #[cfg(not(unix))]
    Tcp(TcpListener),
}

impl IpcListener {
    fn accept(&self) -> std::io::Result<IpcStream> {
        match self {
            #[cfg(unix)]
            Self::Unix(l) => l.accept().map(|(s, _)| IpcStream::Unix(s)),
            #[cfg(not(unix))]
            Self::Tcp(l) => l.accept().map(|(s, _)| IpcStream::Tcp(s)),
        }
    }
}

#[cfg(unix)]
fn bind_listener(session_id: &str) -> std::io::Result<(IpcListener, String, Option<PathBuf>)> {
    use std::os::unix::fs::PermissionsExt;

    let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_dir() && p.as_os_str().len() < 50).unwrap_or_else(std::env::temp_dir);
    let sock_path = base.join(format!("ec-{session_id}.sock"));
    let _ = std::fs::remove_file(&sock_path);
    let listener = std::os::unix::net::UnixListener::bind(&sock_path)?;
    if let Err(e) = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600)) {
        drop(listener);
        let _ = std::fs::remove_file(&sock_path);
        return Err(e);
    }
    listener.set_nonblocking(true)?;
    let addr = format!("unix://{}", sock_path.display());
    Ok((IpcListener::Unix(listener), addr, Some(sock_path)))
}

#[cfg(not(unix))]
fn bind_listener(_session_id: &str) -> std::io::Result<(IpcListener, String, Option<PathBuf>)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let addr = format!("tcp://{}", listener.local_addr()?);
    Ok((IpcListener::Tcp(listener), addr, None))
}

fn read_json_line<T: serde::de::DeserializeOwned>(reader: &mut BufReader<IpcStream>) -> Result<Option<T>, String> {
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader.take(MAX_LINE).read_until(b'\n', &mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(None);
        }
        let line = String::from_utf8_lossy(&buf);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        return serde_json::from_str::<T>(trimmed).map(Some).map_err(|e| format!("bad editor IPC message: {e}"));
    }
}

fn write_json_line<T: Serialize>(writer: &mut IpcStream, msg: &T) -> std::io::Result<()> {
    let mut line = serde_json::to_string(msg).map_err(std::io::Error::other)?;
    line.push('\n');
    writer.write_all(line.as_bytes())?;
    writer.flush()
}

struct ListenerCfg {
    listener: IpcListener,
    session_id: String,
    auth_token: String,
    inbound_tx: Sender<EditorEvent>,
    connected: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    pending: Arc<AtomicUsize>,
    wake: Arc<dyn Fn() + Send + Sync>,
    socket_path: Arc<Mutex<Option<PathBuf>>>,
}

fn push_event(cfg: &ListenerCfg, event: EditorEvent) -> bool {
    cfg.pending.fetch_add(1, Ordering::Relaxed);
    if cfg.inbound_tx.send(event).is_err() {
        cfg.pending.fetch_sub(1, Ordering::Relaxed);
        return false;
    }
    (cfg.wake)();
    true
}

fn remove_socket(slot: &Mutex<Option<PathBuf>>) {
    if let Some(path) = slot.lock().unwrap_or_else(PoisonError::into_inner).take() {
        let _ = std::fs::remove_file(path);
    }
}

fn drain_early_outbound(rx: &Receiver<HostToEditor>, early: &mut Vec<HostToEditor>) -> bool {
    while let Ok(msg) = rx.try_recv() {
        let is_close = matches!(msg, HostToEditor::Close {});
        early.push(msg);
        if is_close {
            return true;
        }
    }
    false
}

fn authenticate(stream: IpcStream, session_id: &str, auth_token: &str) -> Option<(BufReader<IpcStream>, IpcStream)> {
    let _ = stream.set_read_timeout(Some(AUTH_TIMEOUT));
    let writer = stream.try_clone().ok()?;
    let mut reader = BufReader::new(stream);
    let msg = read_json_line::<EditorToHost>(&mut reader).ok()??;
    match msg {
        EditorToHost::Hello { session_id: got_id, auth_token: got_tok } if constant_time_eq(&got_id, session_id) && constant_time_eq(&got_tok, auth_token) => {
            let _ = reader.get_ref().set_read_timeout(None);
            let _ = writer.set_write_timeout(Some(WRITE_TIMEOUT));
            Some((reader, writer))
        }
        _ => None,
    }
}

fn wait_for_client(cfg: &ListenerCfg, outbound_rx: &Receiver<HostToEditor>, early: &mut Vec<HostToEditor>) -> Option<(BufReader<IpcStream>, IpcStream)> {
    loop {
        if drain_early_outbound(outbound_rx, early) || cfg.shutdown.load(Ordering::Relaxed) {
            return None;
        }
        match cfg.listener.accept() {
            Ok(stream) => {
                if let Some(pair) = authenticate(stream, &cfg.session_id, &cfg.auth_token) {
                    return Some(pair);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(ACCEPT_POLL);
            }
            Err(e) => {
                let _ = push_event(cfg, EditorEvent::Disconnected(Some(format!("editor IPC accept failed: {e}"))));
                return None;
            }
        }
    }
}

fn run_listener(cfg: ListenerCfg, outbound_rx: Receiver<HostToEditor>) {
    let mut early = Vec::new();
    let Some((mut reader, mut writer)) = wait_for_client(&cfg, &outbound_rx, &mut early) else {
        remove_socket(&cfg.socket_path);
        return;
    };
    if drain_early_outbound(&outbound_rx, &mut early) {
        for msg in early {
            let is_close = matches!(msg, HostToEditor::Close {});
            if write_json_line(&mut writer, &msg).is_err() || is_close {
                break;
            }
        }
        writer.shutdown(Shutdown::Both);
        remove_socket(&cfg.socket_path);
        return;
    }
    for msg in early {
        if write_json_line(&mut writer, &msg).is_err() {
            writer.shutdown(Shutdown::Both);
            let _ = push_event(&cfg, EditorEvent::Disconnected(Some("editor closed before handshake completed".into())));
            remove_socket(&cfg.socket_path);
            return;
        }
    }

    cfg.connected.store(true, Ordering::Relaxed);
    if !push_event(&cfg, EditorEvent::Connected) {
        writer.shutdown(Shutdown::Both);
        remove_socket(&cfg.socket_path);
        return;
    }

    let writer_handle = std::thread::Builder::new().name(format!("ec-ed-wr {}", cfg.session_id)).spawn(move || {
        while let Ok(msg) = outbound_rx.recv() {
            let is_close = matches!(msg, HostToEditor::Close {});
            if write_json_line(&mut writer, &msg).is_err() {
                break;
            }
            if is_close {
                writer.shutdown(Shutdown::Both);
                return;
            }
        }
    });

    let disconnect_reason = loop {
        match read_json_line::<EditorToHost>(&mut reader) {
            Ok(Some(msg)) => {
                let is_closed = matches!(msg, EditorToHost::Closed {});
                if !push_event(&cfg, EditorEvent::Message(msg)) {
                    break None;
                }
                if is_closed {
                    break None;
                }
            }
            Ok(None) => break None,
            Err(e) => break Some(e),
        }
    };

    cfg.connected.store(false, Ordering::Relaxed);
    cfg.shutdown.store(true, Ordering::Relaxed);
    if let Ok(handle) = writer_handle {
        drop(handle);
    }
    let _ = push_event(&cfg, EditorEvent::Disconnected(disconnect_reason));
    remove_socket(&cfg.socket_path);
}

/// Host-side IPC endpoint for a single standalone external editor window.
pub struct EditorEndpoint {
    session_id: String,
    ipc_addr: String,
    auth_token: String,
    inbound_rx: Mutex<Receiver<EditorEvent>>,
    outbound_tx: Sender<HostToEditor>,
    connected: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    pending: Arc<AtomicUsize>,
    socket_path: Arc<Mutex<Option<PathBuf>>>,
}

impl EditorEndpoint {
    /// Create and bind a new per-session IPC endpoint and start its listener thread.
    pub fn create(wake: Arc<dyn Fn() + Send + Sync>) -> std::io::Result<Self> {
        let session_id = generate_session_id();
        let auth_token = generate_auth_token();
        let (listener, ipc_addr, sock_path) = bind_listener(&session_id)?;
        let (inbound_tx, inbound_rx) = channel();
        let (outbound_tx, outbound_rx) = channel();
        let connected = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(AtomicBool::new(false));
        let pending = Arc::new(AtomicUsize::new(0));
        let socket_path = Arc::new(Mutex::new(sock_path));
        let cfg = ListenerCfg {
            listener,
            session_id: session_id.clone(),
            auth_token: auth_token.clone(),
            inbound_tx,
            connected: Arc::clone(&connected),
            shutdown: Arc::clone(&shutdown),
            pending: Arc::clone(&pending),
            wake,
            socket_path: Arc::clone(&socket_path),
        };
        let spawned = std::thread::Builder::new().name(format!("ec-ed-ipc {session_id}")).spawn(move || run_listener(cfg, outbound_rx));
        if let Err(e) = spawned {
            remove_socket(&socket_path);
            return Err(e);
        }
        Ok(Self { session_id, ipc_addr, auth_token, inbound_rx: Mutex::new(inbound_rx), outbound_tx, connected, shutdown, pending, socket_path })
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn ipc_addr(&self) -> &str {
        &self.ipc_addr
    }

    pub fn auth_token(&self) -> &str {
        &self.auth_token
    }

    pub fn socket_path(&self) -> Option<PathBuf> {
        self.socket_path.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    pub fn has_pending(&self) -> bool {
        self.pending.load(Ordering::Relaxed) > 0
    }

    /// Queue a message to send to the editor window. Returns `false` if the channel is closed.
    pub fn send(&self, msg: HostToEditor) -> bool {
        self.outbound_tx.send(msg).is_ok()
    }

    /// Non-blockingly pop the next event received from the editor window.
    pub fn try_recv(&self) -> Option<EditorEvent> {
        let ev = self.inbound_rx.lock().unwrap_or_else(PoisonError::into_inner).try_recv().ok()?;
        let prev = self.pending.load(Ordering::Relaxed);
        if prev > 0 {
            self.pending.fetch_sub(1, Ordering::Relaxed);
        }
        Some(ev)
    }

    /// Ask the editor to close and stop accepting connections on this endpoint.
    pub fn close(&self) {
        let _ = self.outbound_tx.send(HostToEditor::Close {});
        self.shutdown.store(true, Ordering::Relaxed);
        remove_socket(&self.socket_path);
    }
}

impl Drop for EditorEndpoint {
    fn drop(&mut self) {
        self.close();
    }
}

/// Editor-side IPC client helper for Rust plug-ins (and tests) connecting to an [`EditorEndpoint`].
pub struct EditorClient {
    reader: BufReader<IpcStream>,
    writer: IpcStream,
}

impl EditorClient {
    /// Connect to `ipc_addr` (`unix://<path>` or bare `/...` on Unix, or `tcp://<host:port>`).
    pub fn connect(ipc_addr: &str) -> Result<Self, String> {
        let stream = if let Some(addr) = ipc_addr.strip_prefix("tcp://") {
            TcpStream::connect(addr).map(IpcStream::Tcp).map_err(|e| format!("connect {ipc_addr}: {e}"))?
        } else {
            #[cfg(unix)]
            {
                let path = ipc_addr.strip_prefix("unix://").unwrap_or(ipc_addr);
                std::os::unix::net::UnixStream::connect(path).map(IpcStream::Unix).map_err(|e| format!("connect {ipc_addr}: {e}"))?
            }
            #[cfg(not(unix))]
            {
                return Err(format!("unsupported IPC address `{ipc_addr}`"));
            }
        };
        let writer = stream.try_clone().map_err(|e| e.to_string())?;
        Ok(Self { reader: BufReader::new(stream), writer })
    }

    pub fn hello(&mut self, session_id: &str, auth_token: &str) -> Result<(), String> {
        self.send(&EditorToHost::Hello { session_id: session_id.to_string(), auth_token: auth_token.to_string() })
    }

    pub fn send(&mut self, msg: &EditorToHost) -> Result<(), String> {
        write_json_line(&mut self.writer, msg).map_err(|e| format!("editor IPC send: {e}"))
    }

    pub fn recv(&mut self) -> Result<Option<HostToEditor>, String> {
        read_json_line(&mut self.reader)
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.reader.get_ref().set_read_timeout(timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_event(ep: &EditorEndpoint) -> EditorEvent {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if let Some(ev) = ep.try_recv() {
                return ev;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for editor IPC event");
    }

    #[test]
    fn message_variants_round_trip() {
        let samples = vec![
            EditorToHost::Hello { session_id: "s".into(), auth_token: "t".into() },
            EditorToHost::RequestFrame { time: Some(1.5), max_dim: Some(512) },
            EditorToHost::PreviewParams {
                set_params: vec![UiParamUpdate { id: "amount".into(), value: serde_json::json!(0.5) }],
                merge_key: Some("drag".into()),
            },
            EditorToHost::Commit { set_params: vec![] },
            EditorToHost::Cancel {},
            EditorToHost::Closed {},
        ];
        for s in samples {
            let j = serde_json::to_string(&s).unwrap();
            assert_eq!(serde_json::from_str::<EditorToHost>(&j).unwrap(), s);
        }
        assert_eq!(serde_json::from_str::<EditorToHost>(r#"{"op":"cancel"}"#).unwrap(), EditorToHost::Cancel {});
        assert_eq!(serde_json::from_str::<HostToEditor>(r#"{"op":"focus"}"#).unwrap(), HostToEditor::Focus {});
        assert_eq!(serde_json::from_str::<HostToEditor>(r#"{"op":"close"}"#).unwrap(), HostToEditor::Close {});
    }

    #[test]
    fn endpoint_permissions_auth_ping_pong_and_cleanup() {
        let ep = EditorEndpoint::create(Arc::new(|| {})).unwrap();
        let sock_path = ep.socket_path();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let sp = sock_path.as_ref().expect("unix socket path");
            assert_eq!(std::fs::metadata(sp).unwrap().permissions().mode() & 0o777, 0o600);
        }

        // Wrong token must be rejected without closing the endpoint.
        let mut bad = EditorClient::connect(ep.ipc_addr()).unwrap();
        bad.hello(ep.session_id(), "wrong-token").unwrap();
        bad.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        assert!(matches!(bad.recv(), Ok(None) | Err(_)));
        assert!(!ep.is_connected());

        // Valid hello succeeds and keeps pipelined messages.
        let mut client = EditorClient::connect(ep.ipc_addr()).unwrap();
        client.hello(ep.session_id(), ep.auth_token()).unwrap();
        client.send(&EditorToHost::RequestFrame { time: Some(0.25), max_dim: Some(128) }).unwrap();
        assert!(matches!(wait_event(&ep), EditorEvent::Connected));
        assert!(ep.is_connected());
        assert!(matches!(wait_event(&ep), EditorEvent::Message(EditorToHost::RequestFrame { time: Some(0.25), max_dim: Some(128) })));

        // Ping-pong frame exchange writes non-overlapping exact RGBA f32 pixels.
        let mut sx = SessionExchange::create().unwrap();
        let ex_path = sx.path().to_path_buf();
        let px1 = vec![[0.1, 0.2, 0.3, 1.0]; 4];
        let r1 = sx.write_frame(2, 2, [0.0, 0.0], 1.0, &px1).unwrap();
        let px2 = vec![[0.9, 0.8, 0.7, 0.5]; 4];
        let r2 = sx.write_frame(2, 2, [1.0, 2.0], 0.5, &px2).unwrap();
        assert_ne!(r1.offset, r2.offset);

        let mut reader = Exchange::open(&ex_path).unwrap();
        assert_eq!(reader.read(&r1).unwrap(), px1);
        assert_eq!(reader.read(&r2).unwrap(), px2);

        ep.send(HostToEditor::FrameReady { time: 0.25, image: r2, layer_size: [2.0, 2.0], comp_size: [4.0, 4.0] });
        client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert!(matches!(client.recv().unwrap(), Some(HostToEditor::FrameReady { time: 0.25, image, .. }) if image == r2));

        // Clean close flushes `close` message and cleans up files.
        ep.close();
        assert!(matches!(client.recv().unwrap(), Some(HostToEditor::Close {})));
        drop(client);
        drop(reader);
        drop(ep);
        drop(sx);
        if let Some(sp) = sock_path {
            assert!(!sp.exists(), "socket file should be removed");
        }
        assert!(!ex_path.exists(), "exchange file should be removed");
    }
}
