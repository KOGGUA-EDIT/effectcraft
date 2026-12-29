//! EffectCraft's side of a helper: the child process, its pipes and frame exchange file, and
//! the [`EffectPlugin`] each remote effect is registered as.
//!
//! Nothing a helper does can take EffectCraft down: a helper that exits, hangs past its
//! timeout or answers nonsense is stopped, the render that hit it fails with a message (shown on
//! the effect, the frame is left as it was), and the next render starts the helper again. An
//! effect that took its helper down [`crate::blocklist::CRASH_LIMIT`] times is blocked.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, TryLockError};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use effectcraft_effects::plugin::{
    EffectPlugin, OpenEditorRequest, PluginCacheMode, PluginFrame, PluginHost, PluginImage, PluginManifest, PluginParamKind, PluginParams, UiDrawOp, UiEvent,
    UiEventResponse, clear_plugin_progress, register_progress_thread, set_plugin_progress, unregister_progress_thread,
};

use crate::blocklist;
use crate::frames::Exchange;
use crate::process;
use crate::protocol::{
    BlobRef, HELPER_ARG, ImageRef, MAX_LINE, PROTOCOL_VERSION, RemoteEffect, RenderRequest, Reply, Request, b64_decode, hex_decode, hex_encode, parse_reply,
    request_line,
};

/// How deep renders through one helper may nest (an effect asking for its input, which another
/// effect of the same helper renders, ...).
const MAX_DEPTH: u32 = 16;
/// Restarts allowed per minute before a helper is left stopped until the next scan.
const MAX_RESTARTS_PER_MINUTE: usize = 5;
/// A helper idle for longer than this is pinged before it is used again.
const HEARTBEAT_AFTER: Duration = Duration::from_secs(30);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(10);
const UI_TIMEOUT: Duration = Duration::from_secs(2);
const OPEN_EDITOR_TURN_TIMEOUT: Duration = Duration::from_secs(10);
const OPEN_EDITOR_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest piece of a helper's stderr logged as one line (longer lines are logged in parts).
const MAX_LOG_LINE: u64 = 64 << 10;
/// Rolling cap for callback images/blobs inside the exchange file during one render.
const MAX_CALLBACK_STACK_BYTES: u64 = 256 << 20;

/// [`set_render_timeout`] (milliseconds; 0 = not set).
static RENDER_TIMEOUT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Override the render timeout (tests; `EFFECTCRAFT_HELPER_TIMEOUT` still wins).
pub fn set_render_timeout(t: Duration) {
    RENDER_TIMEOUT_MS.store(u64::try_from(t.as_millis()).unwrap_or(u64::MAX), std::sync::atomic::Ordering::Relaxed);
}

/// Timeout for one render step, `EFFECTCRAFT_HELPER_TIMEOUT` seconds (default 120: heavy
/// plug-ins take a while on their first frame).
fn render_timeout() -> Duration {
    if let Some(s) = env_secs("EFFECTCRAFT_HELPER_TIMEOUT") {
        return Duration::from_secs(s);
    }
    match RENDER_TIMEOUT_MS.load(std::sync::atomic::Ordering::Relaxed) {
        0 => Duration::from_secs(120),
        ms => Duration::from_millis(ms),
    }
}

/// Timeout for start-up, `describe` and `load`, `EFFECTCRAFT_HELPER_LOAD_TIMEOUT` seconds
/// (default 600: scanning large plug-in suites is slow).
fn load_timeout() -> Duration {
    Duration::from_secs(env_secs("EFFECTCRAFT_HELPER_LOAD_TIMEOUT").unwrap_or(600))
}

fn env_secs(k: &str) -> Option<u64> {
    std::env::var(k).ok()?.trim().parse().ok().filter(|s| *s > 0)
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the reader thread passes on.
enum Line {
    Reply(Result<Reply, String>),
    Closed,
}

/// A running helper process.
struct Conn {
    child: Child,
    pgid: u32,
    active_pgid: Arc<AtomicU32>,
    /// Request lines for the writer thread, which owns the helper's stdin: a helper that stops
    /// reading can block that thread, never the render waiting for it ([`Conn::send`]).
    input: Sender<Vec<u8>>,
    /// The writer thread's result for each line, in order.
    written: Receiver<Result<(), String>>,
    rx: Receiver<Line>,
    /// Instances that reported progress on this connection; cleared if the helper stops or crashes.
    progress_instances: Arc<Mutex<HashSet<u64>>>,
    /// Last time the reader thread saw a `progress` notification on this connection.
    last_progress: Arc<Mutex<Option<Instant>>>,
    exchange: Exchange,
    /// The first free byte of the exchange file (images are stacked, see [`Helper::render`]).
    top: u64,
    last_used: Instant,
    generation: u64,
}

impl Conn {
    fn clear_all_progress(&self) {
        let instances: Vec<u64> = lock(&self.progress_instances).drain().collect();
        for instance in instances {
            clear_plugin_progress(instance);
        }
        *lock(&self.last_progress) = None;
    }

    fn clear_instance_progress(&self, instance: u64) {
        lock(&self.progress_instances).remove(&instance);
        clear_plugin_progress(instance);
    }

    /// Write one request, waiting at most `timeout` for the helper to take it.
    fn send(&mut self, r: &Request, timeout: Duration) -> Result<(), Failure> {
        if !matches!(
            r,
            Request::Image { .. }
                | Request::Params { .. }
                | Request::CacheHit { .. }
                | Request::CacheSlot { .. }
                | Request::CacheStored { .. }
                | Request::CacheKey { .. }
        ) {
            *lock(&self.last_progress) = None;
        }
        if let Request::Destroy { instance } = r {
            self.clear_instance_progress(*instance);
        }
        let line = request_line(r).map_err(Failure::Broken)?;
        let closed = || Failure::Broken("can't write to the helper: its input is closed".into());
        self.input.send(line.into_bytes()).map_err(|_| closed())?;
        match self.written.recv_timeout(timeout) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(Failure::Broken(format!("can't write to the helper: {e}"))),
            Err(RecvTimeoutError::Timeout) => {
                Err(Failure::Broken(format!("the helper did not answer within {} s (it stopped reading its input)", timeout.as_secs())))
            }
            Err(RecvTimeoutError::Disconnected) => Err(closed()),
        }
    }

    fn recv(&mut self, timeout: Duration) -> Result<Reply, Failure> {
        let mut wait = timeout;
        loop {
            match self.rx.recv_timeout(wait) {
                Ok(Line::Reply(Ok(Reply::Progress { instance, done, total, message }))) => {
                    // Defense in depth: the reader thread already handles progress notifications.
                    lock(&self.progress_instances).insert(instance);
                    set_plugin_progress(instance, done, total, message);
                    *lock(&self.last_progress) = Some(Instant::now());
                    wait = timeout;
                }
                Ok(Line::Reply(Ok(r))) => return Ok(r),
                Ok(Line::Reply(Err(e))) => return Err(Failure::Broken(e)),
                Ok(Line::Closed) | Err(RecvTimeoutError::Disconnected) => {
                    self.clear_all_progress();
                    // Give the process a moment to finish exiting so its status can be reported.
                    std::thread::sleep(Duration::from_millis(50));
                    let status = match self.child.try_wait() {
                        Ok(Some(s)) => s.to_string(),
                        _ => "closed its output".into(),
                    };
                    return Err(Failure::Broken(format!("the helper stopped ({status})")));
                }
                Err(RecvTimeoutError::Timeout) => {
                    // If the helper reported progress within `timeout`, keep waiting for the remaining window.
                    if let Some(last) = *lock(&self.last_progress) {
                        let elapsed = last.elapsed();
                        if elapsed < timeout {
                            wait = timeout.saturating_sub(elapsed);
                            continue;
                        }
                    }
                    return Err(Failure::Broken(format!("the helper did not answer within {} s", timeout.as_secs())));
                }
            }
        }
    }

    fn call(&mut self, r: &Request, timeout: Duration) -> Result<Reply, Failure> {
        self.send(r, timeout)?;
        self.recv(timeout)
    }

    /// Reserve room for an image of `width × height` at the top of the exchange file.
    fn alloc(&mut self, width: u32, height: u32, origin: [f64; 2], scale: f64) -> Result<ImageRef, String> {
        let at = ImageRef { offset: self.top, width, height, origin, scale };
        let bytes = at.bytes().ok_or_else(|| format!("image {width}×{height} is too large for a helper"))?;
        // Keep images 64-byte aligned for helpers that map the file.
        self.top = self.top.checked_add(bytes.div_ceil(64).saturating_mul(64)).ok_or("frame exchange file too large")?;
        Ok(at)
    }

    /// Reserve room for a raw cache blob of `len` bytes at the top of the exchange file.
    fn alloc_blob(&mut self, len: u64) -> Result<BlobRef, String> {
        if len > effectcraft_effects::plugin_cache::MAX_ENTRY_BYTES as u64 {
            return Err("cache blob exceeds max entry bytes".into());
        }
        let at = BlobRef { offset: self.top, len };
        self.top = self.top.checked_add(len.div_ceil(64).saturating_mul(64)).ok_or("frame exchange file too large")?;
        Ok(at)
    }

    fn stop(self) {
        self.clear_all_progress();
        let Conn { mut child, pgid, active_pgid, input, .. } = self;
        // Ask the helper to shut down cleanly and close stdin, then terminate the entire process group.
        if let Ok(line) = request_line(&Request::Shutdown) {
            let _ = input.send(line.into_bytes());
        }
        drop(input);
        process::terminate_tree(&mut child, pgid, Duration::from_millis(120));
        let _ = active_pgid.compare_exchange(pgid, 0, Ordering::Relaxed, Ordering::Relaxed);
    }
}

/// Why waiting for a helper turn ended early.
pub(crate) enum TurnError {
    Cancelled,
    Busy(String),
}

/// Why a request failed.
enum Failure {
    /// The helper answered with an error and is fine.
    Refused(String),
    /// The helper crashed, hung or broke the protocol: it is stopped.
    Broken(String),
}

/// Whose turn it is to talk to the helper: one thread at a time, re-entered by that thread for
/// nested renders.
#[derive(Default)]
struct Turn {
    owner: Option<ThreadId>,
    depth: u32,
}

struct TurnGuard<'a>(&'a Helper);

impl Drop for TurnGuard<'_> {
    fn drop(&mut self) {
        let mut t = lock(&self.0.turn);
        t.depth = t.depth.saturating_sub(1);
        if t.depth == 0 {
            t.owner = None;
            self.0.turn_cv.notify_all();
        }
    }
}

/// What [`Helper::status`] reports.
#[derive(Clone, Debug, Default)]
pub struct HelperStatus {
    pub program: PathBuf,
    pub name: String,
    pub version: String,
    pub loads: Vec<String>,
    pub running: bool,
    pub effects: usize,
    pub restarts: usize,
    pub last_error: Option<String>,
}

/// One helper program and, while it runs, its process.
pub struct Helper {
    program: PathBuf,
    info: Mutex<HelperStatus>,
    conn: Mutex<Option<Conn>>,
    active_pgid: Arc<AtomicU32>,
    last_progress: Arc<Mutex<Option<Instant>>>,
    render_depth_by_instance: Mutex<HashMap<u64, u32>>,
    turn: Mutex<Turn>,
    turn_cv: Condvar,
    /// Paths loaded with [`Helper::load`], loaded again after a restart.
    loaded: Mutex<Vec<String>>,
    restarts: Mutex<Vec<Instant>>,
    generation: Mutex<u64>,
}

impl Helper {
    /// Start a helper and list its effects.
    pub fn start(program: &Path) -> Result<(Arc<Helper>, Vec<RemoteEffect>, Vec<String>), String> {
        let h = Arc::new(Helper {
            program: program.to_path_buf(),
            info: Mutex::new(HelperStatus { program: program.to_path_buf(), ..Default::default() }),
            conn: Mutex::new(None),
            active_pgid: Arc::new(AtomicU32::new(0)),
            last_progress: Arc::new(Mutex::new(None)),
            render_depth_by_instance: Mutex::new(HashMap::new()),
            turn: Mutex::new(Turn::default()),
            turn_cv: Condvar::new(),
            loaded: Mutex::new(vec![]),
            restarts: Mutex::new(vec![]),
            generation: Mutex::new(0),
        });
        let (effects, errors) = {
            let _turn = h.take_turn()?;
            // A helper that crashes while listing its effects (one bad plug-in) is given a
            // second and third chance: helpers remember what crashed them and skip it.
            let mut last = String::new();
            let mut out = None;
            for _ in 0..3 {
                match h.with_conn(|c| c.call(&Request::Describe, load_timeout())) {
                    Ok(Reply::Effects { effects, errors }) => {
                        out = Some((effects, errors));
                        break;
                    }
                    Ok(other) => last = format!("unexpected reply to describe: {other:?}"),
                    Err(Failure::Refused(e) | Failure::Broken(e)) => last = e,
                }
            }
            out.ok_or_else(|| format!("{}: {last}", program.display()))?
        };
        lock(&h.info).effects = effects.len();
        Ok((h, effects, errors))
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    pub fn status(&self) -> HelperStatus {
        let mut s = lock(&self.info).clone();
        // A render holds the process for as long as the helper works on it: don't wait for it.
        s.running = match self.conn.try_lock() {
            Ok(c) => c.is_some(),
            Err(TryLockError::Poisoned(c)) => c.into_inner().is_some(),
            Err(TryLockError::WouldBlock) => true,
        };
        s.restarts = lock(&self.restarts).len();
        s
    }

    pub fn loads(&self, ext: &str) -> bool {
        lock(&self.info).loads.iter().any(|e| e.eq_ignore_ascii_case(ext))
    }

    pub(crate) fn add_effects(&self, n: usize) {
        let mut i = lock(&self.info);
        i.effects = i.effects.saturating_add(n);
    }

    /// Load effects from a path through the helper ([`Request::Load`]).
    pub fn load(&self, path: &str) -> Result<(Vec<RemoteEffect>, Vec<String>), String> {
        let _turn = self.take_turn()?;
        let r = self.with_conn(|c| c.call(&Request::Load { path: path.to_string() }, load_timeout()));
        match r {
            Ok(Reply::Effects { effects, errors }) => {
                let mut l = lock(&self.loaded);
                if !l.iter().any(|p| p == path) {
                    l.push(path.to_string());
                }
                Ok((effects, errors))
            }
            Ok(Reply::Error { message }) => Err(message),
            Ok(other) => Err(format!("unexpected reply to load: {other:?}")),
            Err(Failure::Refused(e) | Failure::Broken(e)) => Err(e),
        }
    }

    /// Stop the process and its entire process group (it starts again when next needed).
    /// Non-blocking when another thread is currently waiting inside `conn.recv()`.
    pub fn stop(&self) {
        match self.conn.try_lock() {
            Ok(mut g) => {
                if let Some(c) = g.take() {
                    c.stop();
                }
            }
            Err(TryLockError::Poisoned(g)) => {
                if let Some(c) = g.into_inner().take() {
                    c.stop();
                }
            }
            Err(TryLockError::WouldBlock) => {
                let pgid = self.active_pgid.load(Ordering::Relaxed);
                if pgid != 0 {
                    process::terminate_pgid_only(pgid);
                }
                if let Some(c) = lock(&self.conn).take() {
                    c.stop();
                }
            }
        }
    }

    /// Clear progress for `instance` and send `Request::Destroy` if the helper is idle.
    pub fn destroy(&self, instance: u64) {
        clear_plugin_progress(instance);
        let Some(_turn) = self.try_take_turn(Duration::from_millis(50)) else { return };
        if let Some(c) = lock(&self.conn).as_mut() {
            let _ = c.send(&Request::Destroy { instance }, UI_TIMEOUT);
        }
    }

    fn try_take_turn(&self, limit: Duration) -> Option<TurnGuard<'_>> {
        let me = std::thread::current().id();
        let deadline = Instant::now().checked_add(limit);
        let mut t = lock(&self.turn);
        loop {
            match t.owner {
                None => {
                    t.owner = Some(me);
                    t.depth = 1;
                    return Some(TurnGuard(self));
                }
                Some(o) if o == me => {
                    if t.depth >= MAX_DEPTH {
                        return None;
                    }
                    t.depth += 1;
                    return Some(TurnGuard(self));
                }
                Some(_) => {
                    let left = deadline.map_or(Duration::ZERO, |d| d.saturating_duration_since(Instant::now()));
                    if left.is_zero() {
                        return None;
                    }
                    t = self.turn_cv.wait_timeout(t, left).unwrap_or_else(PoisonError::into_inner).0;
                }
            }
        }
    }

    fn take_turn(&self) -> Result<TurnGuard<'_>, String> {
        match self.take_turn_cancellable(|| false) {
            Ok(g) => Ok(g),
            Err(TurnError::Cancelled) => Err("render cancelled".into()),
            Err(TurnError::Busy(e)) => Err(e),
        }
    }

    fn take_turn_cancellable(&self, is_cancelled: impl Fn() -> bool) -> Result<TurnGuard<'_>, TurnError> {
        let me = std::thread::current().id();
        // Bounded, so a thread that can't get the helper (its holder waiting for work that a
        // blocked thread pool would have to do) fails instead of hanging forever. Active
        // `progress` heartbeats keep extending the wait past `load_timeout()`.
        let limit = load_timeout();
        let slice = Duration::from_millis(50);
        let deadline = Instant::now().checked_add(limit);
        let mut t = lock(&self.turn);
        loop {
            match t.owner {
                None => {
                    t.owner = Some(me);
                    t.depth = 1;
                    break;
                }
                Some(o) if o == me => {
                    if t.depth >= MAX_DEPTH {
                        return Err(TurnError::Busy("effects through this helper are nested too deeply".into()));
                    }
                    t.depth += 1;
                    break;
                }
                Some(_) => {
                    if is_cancelled() {
                        return Err(TurnError::Cancelled);
                    }
                    let progress_alive = lock(&self.last_progress).is_some_and(|p| p.elapsed() < render_timeout());
                    let left = deadline.map_or(limit, |d| d.saturating_duration_since(Instant::now()));
                    if left.is_zero() && !progress_alive {
                        return Err(TurnError::Busy(format!("the effect helper was busy for more than {} s", limit.as_secs())));
                    }
                    let wait = if left.is_zero() { slice } else { left.min(slice) };
                    t = self.turn_cv.wait_timeout(t, wait).unwrap_or_else(PoisonError::into_inner).0;
                }
            }
        }
        Ok(TurnGuard(self))
    }

    /// Run `f` on the running process, starting it first if needed. A [`Failure::Broken`]
    /// stops the process.
    fn with_conn<T>(&self, f: impl FnOnce(&mut Conn) -> Result<T, Failure>) -> Result<T, Failure> {
        let mut g = lock(&self.conn);
        if g.is_none() {
            *g = Some(self.spawn().map_err(|e| self.not_started(e))?);
        }
        let Some(c) = g.as_mut() else { return Err(Failure::Broken("the helper is not running".into())) };
        if c.last_used.elapsed() > HEARTBEAT_AFTER && !matches!(c.call(&Request::Ping, HEARTBEAT_TIMEOUT), Ok(Reply::Pong)) {
            if let Some(dead) = g.take() {
                dead.stop();
            }
            self.note_error("the helper stopped answering; restarting it");
            *g = Some(self.spawn().map_err(|e| self.not_started(e))?);
        }
        let Some(c) = g.as_mut() else { return Err(Failure::Broken("the helper is not running".into())) };
        let r = f(c);
        c.last_used = Instant::now();
        if let Err(Failure::Broken(e)) = &r {
            self.note_error(e);
            if let Some(dead) = g.take() {
                dead.stop();
            }
        }
        r
    }

    /// Run `f` on the process a render started on (generation `started`), without starting or
    /// pinging one: mid-render the helper is waiting for the answer to its question. A
    /// [`Failure::Broken`] stops the process. A process already gone was stopped by what broke it
    /// (a nested render, charged there): not charged again to this render's effect.
    fn with_running<T>(&self, started: u64, f: impl FnOnce(&mut Conn) -> Result<T, Failure>) -> Result<T, Failure> {
        let mut g = lock(&self.conn);
        let Some(c) = g.as_mut().filter(|c| c.generation == started) else {
            return Err(Failure::Refused("the helper stopped during the render".into()));
        };
        let r = f(c);
        c.last_used = Instant::now();
        if let Err(Failure::Broken(e)) = &r {
            self.note_error(e);
            if let Some(dead) = g.take() {
                dead.stop();
            }
        }
        r
    }

    /// A helper that could not be started (not installed any more, restarting too often, no
    /// frame exchange file): reported, but not charged to the effect that asked for it, since
    /// nothing it did stopped the helper ([`Failure::Refused`], not [`Failure::Broken`]).
    fn not_started(&self, e: String) -> Failure {
        self.note_error(&e);
        Failure::Refused(e)
    }

    fn note_error(&self, e: &str) {
        log::warn!("helper {}: {e}", self.program.display());
        lock(&self.info).last_error = Some(e.to_string());
    }

    fn spawn(&self) -> Result<Conn, String> {
        {
            let mut r = lock(&self.restarts);
            r.retain(|t| t.elapsed() < Duration::from_secs(60));
            if r.len() >= MAX_RESTARTS_PER_MINUTE {
                return Err("the helper keeps stopping; it stays off until the next scan (Effect ▸ Scan for Effect Helpers)".into());
            }
            r.push(Instant::now());
        }
        let exchange = Exchange::create().map_err(|e| format!("can't create the frame exchange file: {e}"))?;
        let mut cmd = Command::new(&self.program);
        cmd.arg(HELPER_ARG).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        if let Some(dir) = blocklist::state_dir() {
            cmd.env("EFFECTCRAFT_HELPER_STATE_DIR", dir);
        }
        process::configure_child(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| format!("can't start {}: {e}", self.program.display()))?;
        let pgid = child.id();
        self.active_pgid.store(pgid, Ordering::Relaxed);
        let (Some(stdin), Some(stdout), stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
            process::terminate_tree(&mut child, pgid, Duration::ZERO);
            let _ = self.active_pgid.compare_exchange(pgid, 0, Ordering::Relaxed, Ordering::Relaxed);
            return Err("the helper's pipes are unavailable".into());
        };
        let (tx, rx) = channel();
        let progress_instances = Arc::new(Mutex::new(HashSet::new()));
        let last_progress = Arc::clone(&self.last_progress);
        *lock(&last_progress) = None;
        let progress_instances_reader = Arc::clone(&progress_instances);
        let last_progress_reader = Arc::clone(&last_progress);
        let label = self.program.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let l2 = label.clone();
        let spawned = std::thread::Builder::new().name(format!("helper-out {label}")).spawn(move || {
            let mut r = BufReader::new(stdout);
            loop {
                let mut buf = vec![];
                match (&mut r).take(MAX_LINE).read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => {
                        let instances: Vec<u64> = lock(&progress_instances_reader).drain().collect();
                        for instance in instances {
                            clear_plugin_progress(instance);
                        }
                        let _ = tx.send(Line::Closed);
                        return;
                    }
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&buf);
                        match parse_reply(&line) {
                            Some(Ok(Reply::Progress { instance, done, total, message })) => {
                                lock(&progress_instances_reader).insert(instance);
                                *lock(&last_progress_reader) = Some(Instant::now());
                                set_plugin_progress(instance, done, total, message);
                            }
                            Some(reply) => {
                                if tx.send(Line::Reply(reply)).is_err() {
                                    return;
                                }
                            }
                            None => log::info!("helper {l2}: {}", line.trim_end()),
                        }
                    }
                }
            }
        });
        if let Err(e) = spawned {
            process::terminate_tree(&mut child, pgid, Duration::ZERO);
            let _ = self.active_pgid.compare_exchange(pgid, 0, Ordering::Relaxed, Ordering::Relaxed);
            return Err(format!("can't start a reader thread: {e}"));
        }
        let (input, lines) = channel::<Vec<u8>>();
        let (done, written) = channel();
        let writer = std::thread::Builder::new().name(format!("helper-in {label}")).spawn(move || {
            let mut stdin: ChildStdin = stdin;
            for line in lines {
                let r = stdin.write_all(&line).and_then(|_| stdin.flush()).map_err(|e| e.to_string());
                let failed = r.is_err();
                if done.send(r).is_err() || failed {
                    return;
                }
            }
        });
        if let Err(e) = writer {
            process::terminate_tree(&mut child, pgid, Duration::ZERO);
            let _ = self.active_pgid.compare_exchange(pgid, 0, Ordering::Relaxed, Ordering::Relaxed);
            return Err(format!("can't start a writer thread: {e}"));
        }
        if let Some(err) = stderr {
            // Drained to the end whatever it holds (bytes that aren't UTF-8, endless lines): a
            // helper blocked on a full stderr pipe would hang its render.
            let _ = std::thread::Builder::new().name(format!("helper-err {label}")).spawn(move || {
                let mut r = BufReader::new(err);
                let mut buf = vec![];
                loop {
                    buf.clear();
                    match (&mut r).take(MAX_LOG_LINE).read_until(b'\n', &mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(_) => log::info!("helper {label}: {}", String::from_utf8_lossy(&buf).trim_end()),
                    }
                }
            });
        }
        let generation = {
            let mut g = lock(&self.generation);
            *g = g.saturating_add(1);
            *g
        };
        let mut c = Conn {
            child,
            pgid,
            active_pgid: Arc::clone(&self.active_pgid),
            input,
            written,
            rx,
            progress_instances,
            last_progress,
            exchange,
            top: 0,
            last_used: Instant::now(),
            generation,
        };
        let frames = c.exchange.path().to_string_lossy().into_owned();
        match c.call(&Request::Hello { version: PROTOCOL_VERSION, frames }, load_timeout()) {
            Ok(Reply::Hello { version, name, helper_version, loads }) if version == PROTOCOL_VERSION => {
                let mut i = lock(&self.info);
                (i.name, i.version, i.loads) = (name, helper_version, loads);
            }
            Ok(Reply::Hello { version, .. }) => {
                c.stop();
                return Err(format!("the helper speaks protocol {version}; this EffectCraft speaks {PROTOCOL_VERSION}"));
            }
            Ok(Reply::Error { message }) => {
                c.stop();
                return Err(message);
            }
            Ok(other) => {
                c.stop();
                return Err(format!("unexpected reply to hello: {other:?}"));
            }
            Err(Failure::Refused(e) | Failure::Broken(e)) => {
                c.stop();
                return Err(e);
            }
        }
        c.exchange.unlink();
        // After a restart the new process knows no effects yet: list them again (the first
        // start lists them in `Helper::start`), then load what the user loaded before.
        if generation > 1 && !matches!(c.call(&Request::Describe, load_timeout()), Ok(Reply::Effects { .. })) {
            c.stop();
            return Err("the restarted helper could not list its effects".into());
        }
        for path in lock(&self.loaded).clone() {
            if !matches!(c.call(&Request::Load { path: path.clone() }, load_timeout()), Ok(Reply::Effects { .. })) {
                log::warn!("helper {}: reloading {path} failed", self.program.display());
            }
        }
        Ok(c)
    }

    fn flatten_hist(hist: Option<&[[u32; 256]; 5]>) -> Option<Vec<u32>> {
        hist.map(|h| {
            let mut v = Vec::with_capacity(5 * 256);
            for ch in h {
                v.extend_from_slice(ch);
            }
            v
        })
    }

    fn ui_draw(&self, req: &UiReq<'_>, size: [f32; 2]) -> Result<Vec<UiDrawOp>, String> {
        let Some(_turn) = self.try_take_turn(Duration::from_millis(8)) else {
            return Err("busy".into());
        };
        let req = Request::UiDraw {
            effect: req.effect.to_string(),
            param_id: req.param_id.to_string(),
            time: req.time,
            size,
            state: req.state.to_string(),
            flat: req.params.flat.to_vec(),
            texts: req.params.texts.to_vec(),
            histogram: Self::flatten_hist(req.histogram),
        };
        match self.with_conn(|c| c.call(&req, UI_TIMEOUT)) {
            Ok(Reply::UiDraw { ops }) => Ok(ops),
            Ok(Reply::Error { message }) => Err(message),
            Ok(other) => Err(format!("unexpected reply to ui_draw: {other:?}")),
            Err(Failure::Refused(e) | Failure::Broken(e)) => Err(e),
        }
    }

    fn ui_pixels(&self, req: &UiReq<'_>, width: u32, height: u32) -> Result<Option<Vec<u8>>, String> {
        let Some(_turn) = self.try_take_turn(Duration::from_millis(8)) else {
            return Err("busy".into());
        };
        let req = Request::UiPixels {
            effect: req.effect.to_string(),
            param_id: req.param_id.to_string(),
            time: req.time,
            width,
            height,
            state: req.state.to_string(),
            flat: req.params.flat.to_vec(),
            texts: req.params.texts.to_vec(),
            histogram: Self::flatten_hist(req.histogram),
        };
        match self.with_conn(|c| c.call(&req, UI_TIMEOUT)) {
            Ok(Reply::UiPixels { rgba: Some(encoded) }) => {
                let bytes = b64_decode(&encoded)?;
                let expected = (width as usize).saturating_mul(height as usize).saturating_mul(4);
                if bytes.len() == expected { Ok(Some(bytes)) } else { Ok(None) }
            }
            Ok(Reply::UiPixels { rgba: None }) => Ok(None),
            Ok(Reply::Error { message }) => Err(message),
            Ok(other) => Err(format!("unexpected reply to ui_pixels: {other:?}")),
            Err(Failure::Refused(e) | Failure::Broken(e)) => Err(e),
        }
    }

    fn ui_event(&self, effect: &str, param_id: &str, params: &PluginParams, time: f64, state: &str, event: &UiEvent) -> Result<UiEventResponse, String> {
        let Some(_turn) = self.try_take_turn(Duration::from_millis(250)) else {
            return Err("busy".into());
        };
        let req = Request::UiEvent {
            effect: effect.to_string(),
            param_id: param_id.to_string(),
            time,
            state: state.to_string(),
            event: event.clone(),
            flat: params.flat.to_vec(),
            texts: params.texts.to_vec(),
        };
        match self.with_conn(|c| c.call(&req, UI_TIMEOUT)) {
            Ok(Reply::UiEvent { response }) => Ok(response),
            Ok(Reply::Error { message }) => Err(message),
            Ok(other) => Err(format!("unexpected reply to ui_event: {other:?}")),
            Err(Failure::Refused(e) | Failure::Broken(e)) => Err(e),
        }
    }

    fn open_editor(&self, effect: &str, req: &OpenEditorRequest) -> Result<(), String> {
        let Some(_turn) = self.try_take_turn(OPEN_EDITOR_TURN_TIMEOUT) else {
            return Err("the effect helper is busy; try opening the editor again".into());
        };
        let proto_req = Request::OpenEditor {
            session_id: req.session_id.clone(),
            ipc_addr: req.ipc_addr.clone(),
            auth_token: req.auth_token.clone(),
            exchange_path: req.exchange_path.clone(),
            effect: effect.to_string(),
            param_id: req.param_id.clone(),
            time: req.time,
            title: req.title.clone(),
            state: req.state.clone(),
            flat: req.flat.clone(),
            texts: req.texts.clone(),
            input: req.input.map(ImageRef::from),
            layer_size: req.layer_size,
            comp_size: req.comp_size,
            fps: req.fps,
        };
        match self.with_conn(|c| c.call(&proto_req, OPEN_EDITOR_TIMEOUT)) {
            Ok(Reply::EditorOpened { session_id }) if session_id == req.session_id => Ok(()),
            Ok(Reply::EditorOpened { session_id }) => Err(format!("helper opened unexpected editor session `{session_id}`")),
            Ok(Reply::Error { message }) => Err(message),
            Ok(other) => Err(format!("unexpected reply to open_editor: {other:?}")),
            Err(Failure::Refused(e) | Failure::Broken(e)) => Err(e),
        }
    }

    fn padding_cancellable(
        &self,
        effect: &str,
        params: &PluginParams,
        time: f64,
        scale: f64,
        layer_size: [f64; 2],
        host: &dyn PluginHost,
    ) -> Result<u32, TurnError> {
        let _turn = self.take_turn_cancellable(|| host.is_cancelled())?;
        let req = Request::Padding {
            effect: effect.to_string(),
            instance: host.instance_key(),
            time,
            scale,
            layer_size,
            flat: params.flat.to_vec(),
            texts: params.texts.to_vec(),
        };
        match self.with_conn(|c| c.call(&req, render_timeout())) {
            Ok(Reply::Padding { pixels }) => Ok(pixels),
            Ok(Reply::Error { message }) => Err(TurnError::Busy(message)),
            Ok(other) => Err(TurnError::Busy(format!("unexpected reply to padding: {other:?}"))),
            Err(Failure::Refused(e) | Failure::Broken(e)) => Err(TurnError::Busy(e)),
        }
    }

    /// Render one frame through the helper. Images live on a stack in the exchange file: the
    /// frame first, then whatever the helper asks for, freed again when the render ends (nested
    /// renders stack above).
    fn render(&self, effect: &str, frame: &mut PluginFrame, params: &PluginParams, time: f64, host: &dyn PluginHost) -> Result<(), Failure> {
        let _turn = self.take_turn_cancellable(|| host.is_cancelled()).map_err(|e| match e {
            TurnError::Cancelled => Failure::Refused("render cancelled".into()),
            TurnError::Busy(msg) => Failure::Refused(msg),
        })?;
        // The generation of the process this render runs on: taken inside `with_conn`, which
        // may start the process (after a crash or `stop`), so it is never that of a dead one.
        let (at, base, callback_base, started) = self.with_conn(|c| {
            let base = c.top;
            let at = c.alloc(frame.width, frame.height, frame.origin, frame.scale).map_err(Failure::Refused)?;
            // Nothing is sent yet, so the helper is fine (a full disk, say): not its fault.
            if let Err(e) = c.exchange.write(&at, frame.pixels) {
                c.top = base;
                return Err(Failure::Refused(e));
            }
            Ok((at, base, c.top, c.generation))
        })?;
        let instance = host.instance_key();
        let thread = std::thread::current().id();
        {
            let mut depths = lock(&self.render_depth_by_instance);
            *depths.entry(instance).or_insert(0) += 1;
        }
        register_progress_thread(instance, thread);
        struct ProgressGuard<'a> {
            helper: &'a Helper,
            instance: u64,
            thread: ThreadId,
        }
        impl Drop for ProgressGuard<'_> {
            fn drop(&mut self) {
                unregister_progress_thread(self.instance, self.thread);
                let (clear_instance, clear_last) = {
                    let mut depths = lock(&self.helper.render_depth_by_instance);
                    let clear = match depths.get_mut(&self.instance) {
                        Some(d) if *d > 1 => {
                            *d -= 1;
                            false
                        }
                        Some(_) => {
                            depths.remove(&self.instance);
                            true
                        }
                        None => true,
                    };
                    (clear, depths.is_empty())
                };
                if clear_instance {
                    if let Some(c) = lock(&self.helper.conn).as_ref() {
                        c.clear_instance_progress(self.instance);
                    } else {
                        clear_plugin_progress(self.instance);
                    }
                }
                if clear_last {
                    *lock(&self.helper.last_progress) = None;
                }
            }
        }
        let _clear_progress = ProgressGuard { helper: self, instance, thread };
        let req = Request::Render(RenderRequest {
            effect: effect.to_string(),
            instance,
            time,
            frame: at,
            layer_size: frame.layer_size,
            flat: params.flat.to_vec(),
            texts: params.texts.to_vec(),
            key_times: params
                .manifest
                .params
                .iter()
                .filter_map(|p| {
                    let times = host.param_key_times(&p.id);
                    (!times.is_empty()).then(|| (p.id.clone(), times))
                })
                .collect(),
            frame_rate: host.frame_rate(),
            frame_range: host.frame_range(),
        });
        let result = self.converse(effect, req, frame, &at, host, started, callback_base);
        // Free this render's images (and shrink `/dev/shm` pages when returning to the bottom of the stack).
        if let Some(c) = lock(&self.conn).as_mut()
            && c.generation == started
        {
            c.top = base;
            if base == 0 {
                c.exchange.truncate(0);
            }
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn converse(
        &self,
        effect: &str,
        req: Request,
        frame: &mut PluginFrame,
        at: &ImageRef,
        host: &dyn PluginHost,
        started: u64,
        callback_base: u64,
    ) -> Result<(), Failure> {
        let mut next = req;
        let mut pending_alloc = false;
        let mut none_count: u64 = 0;
        let result = loop {
            let reply = match self.with_running(started, |c| c.call(&next, render_timeout())) {
                Ok(r) => r,
                Err(e) => break Err(e),
            };
            if !matches!(reply, Reply::CachePut { .. }) {
                pending_alloc = false;
            }
            next = match reply {
                Reply::Done => break self.with_running(started, |c| c.exchange.read_into(at, frame.pixels).map_err(Failure::Broken)),
                Reply::Error { message } => break Err(Failure::Refused(message)),
                // Host callbacks run without holding the process, so they may render through
                // this helper again (on this thread: the turn is re-entered).
                Reply::InputAt { time } => {
                    let img = host.input_at(time);
                    if img.is_none() {
                        none_count += 1;
                        if none_count <= 5 {
                            log::warn!("helper effect `{effect}`: input_at({time:.6}) returned None (cancelled={})", host.is_cancelled());
                        }
                    }
                    match self.send_image(effect, img, started, callback_base, pending_alloc) {
                        Ok(r) => r,
                        Err(e) => break Err(e),
                    }
                }
                Reply::LayerInput { param, time } => match self.send_image(effect, host.layer_input(&param, time), started, callback_base, pending_alloc) {
                    Ok(r) => r,
                    Err(e) => break Err(e),
                },
                Reply::ParamsAt { time } => Request::Params { values: host.params_at(time) },
                Reply::CacheGet { pool, key } => {
                    let key_bytes = hex_decode(&key).ok();
                    let hit = key_bytes.and_then(|k| host.cache_get(&pool, &k));
                    match self.send_cache_hit(hit, started, callback_base, pending_alloc) {
                        Ok(r) => r,
                        Err(e) => break Err(e),
                    }
                }
                Reply::CacheAlloc { len } => match self.with_running(started, |c| Ok(c.alloc_blob(len).ok())) {
                    Ok(blob) => {
                        pending_alloc = blob.is_some();
                        Request::CacheSlot { blob }
                    }
                    Err(e) => break Err(e),
                },
                Reply::CachePut { pool, key, blob, data_b64, cost_us } => {
                    pending_alloc = false;
                    let key_bytes = hex_decode(&key).ok();
                    let bytes = match (blob, data_b64) {
                        (Some(b), _) => match self.with_running(started, |c| Ok(c.exchange.read_bytes(b.offset, b.len).ok())) {
                            Ok(v) => v,
                            Err(e) => break Err(e),
                        },
                        (None, Some(s)) => b64_decode(&s).ok(),
                        (None, None) => None,
                    };
                    let ok = match (key_bytes, bytes) {
                        (Some(k), Some(data)) => host.cache_put(&pool, &k, data, cost_us),
                        _ => false,
                    };
                    Request::CacheStored { ok }
                }
                Reply::CacheClear { pool } => {
                    host.cache_clear(&pool);
                    Request::CacheStored { ok: true }
                }
                Reply::CacheDeriveKey { pool, extra } => {
                    let extra_bytes = hex_decode(&extra).unwrap_or_default();
                    let key = host.cache_derive_key(&pool, &extra_bytes).map(|k| hex_encode(&k));
                    Request::CacheKey { key }
                }
                other => break Err(Failure::Broken(format!("unexpected reply during a render: {other:?}"))),
            };
        };
        if none_count > 5 {
            log::warn!("helper effect `{effect}`: input_at returned None {none_count} times during render (cancelled={})", host.is_cancelled());
        }
        result
    }

    fn send_cache_hit(&self, data: Option<Arc<[u8]>>, started: u64, callback_base: u64, pending_alloc: bool) -> Result<Request, Failure> {
        let Some(data) = data else {
            return Ok(Request::CacheHit { blob: None });
        };
        let need = (data.len() as u64).div_ceil(64).saturating_mul(64);
        self.with_running(started, |c| {
            if !pending_alloc && c.top > callback_base && c.top.saturating_sub(callback_base).saturating_add(need) > MAX_CALLBACK_STACK_BYTES {
                c.top = callback_base;
            }
            let alloc_base = c.top;
            let mut written = c.alloc_blob(data.len() as u64).and_then(|at| c.exchange.write_bytes(at.offset, &data).map(|()| at));
            if written.is_err() && !pending_alloc && alloc_base > callback_base {
                c.top = callback_base;
                c.exchange.truncate(callback_base);
                written = c.alloc_blob(data.len() as u64).and_then(|at| c.exchange.write_bytes(at.offset, &data).map(|()| at));
            }
            Ok(match written {
                Ok(at) => Request::CacheHit { blob: Some(at) },
                Err(e) => {
                    log::warn!("helper {}: {e}", self.program.display());
                    c.top = alloc_base.min(c.top);
                    Request::CacheHit { blob: None }
                }
            })
        })
    }

    /// Put a callback's image in the exchange file and make the answer. The helper is waiting
    /// for one, so an image that can't be passed on is answered with none (failing here would
    /// leave it waiting, out of step with the next request).
    fn send_image(&self, effect: &str, img: Option<PluginImage>, started: u64, callback_base: u64, pending_alloc: bool) -> Result<Request, Failure> {
        let Some(img) = img else {
            return Ok(Request::Image { image: None });
        };
        if u64::from(img.width).saturating_mul(u64::from(img.height)) != img.pixels.len() as u64 {
            log::warn!("helper effect `{effect}`: callback image size mismatch ({}x{} vs {} pixels)", img.width, img.height, img.pixels.len());
            return Ok(Request::Image { image: None });
        }
        let need = (img.pixels.len() as u64).saturating_mul(16).div_ceil(64).saturating_mul(64);
        self.with_running(started, |c| {
            if !pending_alloc && c.top > callback_base && c.top.saturating_sub(callback_base).saturating_add(need) > MAX_CALLBACK_STACK_BYTES {
                c.top = callback_base;
            }
            let alloc_base = c.top;
            let mut written = c.alloc(img.width, img.height, img.origin, img.scale).and_then(|at| c.exchange.write(&at, &img.pixels).map(|()| at));
            if written.is_err() && !pending_alloc && alloc_base > callback_base {
                c.top = callback_base;
                c.exchange.truncate(callback_base);
                written = c.alloc(img.width, img.height, img.origin, img.scale).and_then(|at| c.exchange.write(&at, &img.pixels).map(|()| at));
            }
            Ok(match written {
                Ok(at) => Request::Image { image: Some(at) },
                Err(e) => {
                    log::warn!("helper {}: exchange write failed for `{effect}`: {e}", self.program.display());
                    c.top = alloc_base.min(c.top);
                    Request::Image { image: None }
                }
            })
        })
    }
}

struct UiReq<'a> {
    effect: &'a str,
    param_id: &'a str,
    params: &'a PluginParams<'a>,
    time: f64,
    state: &'a str,
    histogram: Option<&'a [[u32; 256]; 5]>,
}

impl Drop for Helper {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A helper's effect, registered like any plug-in effect.
pub struct HelperEffect {
    helper: Arc<Helper>,
    manifest: PluginManifest,
    padding: bool,
    custom_ui: bool,
    external_editor: bool,
}

impl HelperEffect {
    pub fn new(helper: Arc<Helper>, remote: RemoteEffect) -> HelperEffect {
        let has_ui = remote.custom_ui || remote.manifest.params.iter().any(|p| matches!(p.kind, PluginParamKind::CustomUi { .. }));
        let has_ext_editor =
            remote.external_editor || remote.manifest.params.iter().any(|p| matches!(p.kind, PluginParamKind::CustomUi { external_editor: true, .. }));
        HelperEffect { helper, manifest: remote.manifest, padding: remote.padding, custom_ui: has_ui, external_editor: has_ext_editor }
    }
}

/// A host for [`EffectPlugin::render`] without services.
struct NoHost;

impl PluginHost for NoHost {
    fn input_at(&self, _: f64) -> Option<PluginImage> {
        None
    }
    fn layer_input(&self, _: &str, _: f64) -> Option<PluginImage> {
        None
    }
    fn params_at(&self, _: f64) -> Option<(Vec<f64>, Vec<String>)> {
        None
    }
    fn frame_rate(&self) -> f64 {
        30.0
    }
    fn time(&self) -> f64 {
        0.0
    }
}

impl EffectPlugin for HelperEffect {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn render(&self, frame: &mut PluginFrame, params: &PluginParams, time: f64) -> Result<(), String> {
        self.render_v2(frame, params, time, &NoHost)
    }

    fn source(&self) -> String {
        format!("helper: {}", self.helper.program.display())
    }

    fn reads_other_times(&self) -> bool {
        matches!(self.manifest.cache.mode, PluginCacheMode::Temporal | PluginCacheMode::Uncached)
    }

    fn reads_param_history(&self) -> bool {
        match self.manifest.cache.mode {
            PluginCacheMode::Auto => true,
            PluginCacheMode::Stateless | PluginCacheMode::TimeDependent => self.manifest.cache.reads_param_history,
            PluginCacheMode::Temporal | PluginCacheMode::Uncached => true,
        }
    }

    fn temporal_radius(&self) -> Option<u32> {
        match self.manifest.cache.mode {
            PluginCacheMode::Auto | PluginCacheMode::Uncached => None,
            PluginCacheMode::Stateless | PluginCacheMode::TimeDependent => (!self.manifest.cache.reads_param_history).then_some(0),
            PluginCacheMode::Temporal => (!self.manifest.cache.reads_param_history).then_some(self.manifest.cache.temporal_radius).flatten(),
        }
    }

    fn padding(&self, params: &PluginParams, time: f64, scale: f64, layer_size: [f64; 2], instance_key: u64) -> u32 {
        struct PadHost(u64);
        impl PluginHost for PadHost {
            fn input_at(&self, _: f64) -> Option<PluginImage> {
                None
            }
            fn layer_input(&self, _: &str, _: f64) -> Option<PluginImage> {
                None
            }
            fn params_at(&self, _: f64) -> Option<(Vec<f64>, Vec<String>)> {
                None
            }
            fn frame_rate(&self) -> f64 {
                30.0
            }
            fn time(&self) -> f64 {
                0.0
            }
            fn instance_key(&self) -> u64 {
                self.0
            }
        }
        self.padding_v2(params, time, scale, layer_size, &PadHost(instance_key))
    }

    fn padding_v2(&self, params: &PluginParams, time: f64, scale: f64, layer_size: [f64; 2], host: &dyn PluginHost) -> u32 {
        if !self.padding || blocklist::is_blocked(&self.manifest.id) {
            return 0;
        }
        match self.helper.padding_cancellable(&self.manifest.id, params, time, scale, layer_size, host) {
            Ok(p) => p,
            Err(TurnError::Cancelled) => 0,
            Err(TurnError::Busy(e)) => {
                log::warn!("helper effect `{}`: padding: {e}", self.manifest.id);
                0
            }
        }
    }

    fn destroy(&self, instance: u64) {
        self.helper.destroy(instance);
    }

    fn render_v2(&self, frame: &mut PluginFrame, params: &PluginParams, time: f64, host: &dyn PluginHost) -> Result<(), String> {
        let id = &self.manifest.id;
        if blocklist::is_blocked(id) {
            return Err(format!(
                "{} is turned off: it stopped its helper {} times (Effect ▸ Scan for Effect Helpers with retry turns it back on)",
                self.manifest.name,
                blocklist::CRASH_LIMIT
            ));
        }
        match self.helper.render(id, frame, params, time, host) {
            Ok(()) => Ok(()),
            Err(Failure::Refused(e)) => Err(e),
            Err(Failure::Broken(e)) => {
                blocklist::note_crash(id);
                Err(format!("{}: the effect helper failed: {e}", self.manifest.name))
            }
        }
    }

    fn ui_draw(
        &self,
        param_id: &str,
        params: &PluginParams,
        time: f64,
        size: [f32; 2],
        state: &str,
        histogram: Option<&[[u32; 256]; 5]>,
    ) -> Result<Vec<UiDrawOp>, String> {
        if !self.custom_ui || blocklist::is_blocked(&self.manifest.id) {
            return Ok(Vec::new());
        }
        let req = UiReq { effect: &self.manifest.id, param_id, params, time, state, histogram };
        self.helper.ui_draw(&req, size)
    }

    fn ui_pixels(
        &self,
        param_id: &str,
        params: &PluginParams,
        time: f64,
        width: u32,
        height: u32,
        state: &str,
        histogram: Option<&[[u32; 256]; 5]>,
    ) -> Result<Option<Vec<u8>>, String> {
        if !self.custom_ui || blocklist::is_blocked(&self.manifest.id) {
            return Ok(None);
        }
        let req = UiReq { effect: &self.manifest.id, param_id, params, time, state, histogram };
        self.helper.ui_pixels(&req, width, height)
    }

    fn ui_event(&self, param_id: &str, params: &PluginParams, time: f64, state: &str, event: &UiEvent) -> Result<UiEventResponse, String> {
        if !self.custom_ui || blocklist::is_blocked(&self.manifest.id) {
            return Ok(UiEventResponse::default());
        }
        self.helper.ui_event(&self.manifest.id, param_id, params, time, state, event)
    }

    fn supports_external_editor(&self, param_id: &str) -> bool {
        if !self.external_editor || blocklist::is_blocked(&self.manifest.id) {
            return false;
        }
        let any_param_flag = self.manifest.params.iter().any(|p| matches!(p.kind, PluginParamKind::CustomUi { external_editor: true, .. }));
        if any_param_flag {
            self.manifest.params.iter().any(|p| p.id == param_id && matches!(p.kind, PluginParamKind::CustomUi { external_editor: true, .. }))
        } else {
            self.manifest.params.iter().any(|p| p.id == param_id && matches!(p.kind, PluginParamKind::CustomUi { .. }))
        }
    }

    fn open_editor(&self, req: &OpenEditorRequest) -> Result<(), String> {
        if !self.supports_external_editor(&req.param_id) {
            return Err("this plug-in does not provide an external editor".into());
        }
        self.helper.open_editor(&self.manifest.id, req)
    }
}
