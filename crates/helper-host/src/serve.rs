//! The helper side of the protocol: [`serve`] answers EffectCraft's requests with any set of
//! [`EffectPlugin`]s, so a helper program only has to provide its effects ([`Provider`]).
//! The fake helper in the tests and the OpenFX helper both use it.
//!
//! During a render the plug-in's [`PluginHost`] calls become requests to EffectCraft
//! ([`Reply::InputAt`], ...). While a helper waits for the answer, EffectCraft may send a nested
//! [`Request::Render`] (an effect of this helper further up the same layer's stack); it is
//! served right away, on the same stack, before the wait goes on.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::sync::Arc;

use effectcraft_effects::plugin::{EditorImageRef, EffectPlugin, OpenEditorRequest, PluginFrame, PluginHost, PluginImage, PluginParamKind, PluginParams};

use crate::frames::Exchange;
use crate::protocol::{ImageRef, MAX_LINE, PROTOCOL_VERSION, RemoteEffect, RenderRequest, Reply, Request, b64_encode, hex_decode, hex_encode, reply_line};

/// How deep nested renders may go.
const MAX_DEPTH: u32 = 16;

/// What a helper program offers.
pub trait Provider {
    /// The helper's display name (`OpenFX`).
    fn name(&self) -> String;
    /// The helper's own version.
    fn version(&self) -> String {
        String::new()
    }
    /// File extensions [`Provider::load`] accepts (`["ofx"]`).
    fn loads(&self) -> Vec<String> {
        vec![]
    }
    /// The effects available at start-up, and errors worth reporting.
    fn effects(&mut self) -> (Vec<Arc<dyn EffectPlugin>>, Vec<String>);
    /// Load effects from a file or folder the user picked.
    fn load(&mut self, _path: &str) -> Result<(Vec<Arc<dyn EffectPlugin>>, Vec<String>), String> {
        Err("this helper does not load files".into())
    }
    /// Whether EffectCraft should ask for padding before each render of `effect`.
    fn wants_padding(&self, _effect: &dyn EffectPlugin) -> bool {
        true
    }
    /// The effect instance is gone.
    fn destroy(&mut self, _instance: u64) {}
}

/// Serve requests on stdin / stdout until EffectCraft says `shutdown` or closes the pipe.
pub fn serve(provider: &mut dyn Provider) -> Result<(), String> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    serve_io(provider, stdin.lock(), stdout.lock())
}

/// [`serve`] on any reader / writer.
pub fn serve_io(provider: &mut dyn Provider, input: impl BufRead, output: impl Write) -> Result<(), String> {
    let mut s = Server { provider, input: Box::new(input), output: Box::new(output), exchange: None, effects: HashMap::new(), depth: 0 };
    loop {
        let Some(req) = s.next_request()? else { return Ok(()) };
        if matches!(req, Request::Shutdown) {
            return Ok(());
        }
        s.handle(req)?;
    }
}

struct Server<'p> {
    provider: &'p mut dyn Provider,
    input: Box<dyn BufRead + 'p>,
    output: Box<dyn Write + 'p>,
    exchange: Option<Exchange>,
    effects: HashMap<String, Arc<dyn EffectPlugin>>,
    depth: u32,
}

impl Server<'_> {
    /// The next request; `None` when the pipe closed.
    fn next_request(&mut self) -> Result<Option<Request>, String> {
        loop {
            let mut buf = vec![];
            let n = (&mut self.input).take(MAX_LINE).read_until(b'\n', &mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                return Ok(None);
            }
            let line = String::from_utf8_lossy(&buf);
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Request>(line.trim()) {
                Ok(r) => return Ok(Some(r)),
                Err(e) => self.send(&Reply::Error { message: format!("bad request: {e}") })?,
            }
        }
    }

    fn send(&mut self, r: &Reply) -> Result<(), String> {
        let line = reply_line(r)?;
        self.output.write_all(line.as_bytes()).and_then(|_| self.output.flush()).map_err(|e| e.to_string())
    }

    fn describe(&mut self, list: Vec<Arc<dyn EffectPlugin>>, errors: Vec<String>) -> Result<(), String> {
        let mut effects = vec![];
        for e in list {
            let manifest = e.manifest().clone();
            let custom_ui = manifest.params.iter().any(|p| matches!(p.kind, PluginParamKind::CustomUi { .. }));
            let external_editor = manifest.params.iter().any(|p| matches!(p.kind, PluginParamKind::CustomUi { external_editor: true, .. }));
            effects.push(RemoteEffect { padding: self.provider.wants_padding(e.as_ref()), custom_ui, external_editor, manifest: manifest.clone() });
            self.effects.insert(manifest.id, e);
        }
        self.send(&Reply::Effects { effects, errors })
    }

    /// Answer one request (anything but `shutdown`).
    fn handle(&mut self, req: Request) -> Result<(), String> {
        match req {
            Request::Hello { version, frames } => {
                if version != PROTOCOL_VERSION {
                    return self.send(&Reply::Error { message: format!("this helper speaks protocol {PROTOCOL_VERSION}, not {version}") });
                }
                match Exchange::open(Path::new(&frames)) {
                    Ok(x) => self.exchange = Some(x),
                    Err(e) => return self.send(&Reply::Error { message: format!("can't open the frame exchange file: {e}") }),
                }
                let (name, helper_version, loads) = (self.provider.name(), self.provider.version(), self.provider.loads());
                self.send(&Reply::Hello { version: PROTOCOL_VERSION, name, helper_version, loads })
            }
            Request::Describe => {
                let (list, errors) = self.provider.effects();
                self.describe(list, errors)
            }
            Request::Load { path } => match self.provider.load(&path) {
                Ok((list, errors)) => self.describe(list, errors),
                Err(message) => self.send(&Reply::Error { message }),
            },
            Request::Padding { effect, instance, time, scale, layer_size, flat, texts } => {
                let Some(e) = self.effects.get(&effect).cloned() else {
                    return self.send(&Reply::Error { message: format!("unknown effect `{effect}`") });
                };
                let params = PluginParams { manifest: e.manifest(), flat: &flat, texts: &texts };
                let pixels = e.padding(&params, time, scale, layer_size, instance);
                self.send(&Reply::Padding { pixels })
            }
            Request::Render(r) => match self.render(&r) {
                Ok(()) => self.send(&Reply::Done),
                Err(message) => self.send(&Reply::Error { message }),
            },
            Request::Destroy { instance } => {
                self.provider.destroy(instance);
                Ok(())
            }
            Request::UiDraw { effect, param_id, time, size, state, flat, texts, histogram } => {
                let Some(e) = self.effects.get(&effect).cloned() else {
                    return self.send(&Reply::Error { message: format!("unknown effect `{effect}`") });
                };
                let params = PluginParams { manifest: e.manifest(), flat: &flat, texts: &texts };
                let hist = unflatten_hist(histogram.as_deref());
                match e.ui_draw(&param_id, &params, time, size, &state, hist.as_ref()) {
                    Ok(ops) => self.send(&Reply::UiDraw { ops }),
                    Err(message) => self.send(&Reply::Error { message }),
                }
            }
            Request::UiPixels { effect, param_id, time, width, height, state, flat, texts, histogram } => {
                let Some(e) = self.effects.get(&effect).cloned() else {
                    return self.send(&Reply::Error { message: format!("unknown effect `{effect}`") });
                };
                let params = PluginParams { manifest: e.manifest(), flat: &flat, texts: &texts };
                let hist = unflatten_hist(histogram.as_deref());
                match e.ui_pixels(&param_id, &params, time, width, height, &state, hist.as_ref()) {
                    Ok(rgba) => self.send(&Reply::UiPixels { rgba: rgba.map(|b| b64_encode(&b)) }),
                    Err(message) => self.send(&Reply::Error { message }),
                }
            }
            Request::UiEvent { effect, param_id, time, state, event, flat, texts } => {
                let Some(e) = self.effects.get(&effect).cloned() else {
                    return self.send(&Reply::Error { message: format!("unknown effect `{effect}`") });
                };
                let params = PluginParams { manifest: e.manifest(), flat: &flat, texts: &texts };
                match e.ui_event(&param_id, &params, time, &state, &event) {
                    Ok(response) => self.send(&Reply::UiEvent { response }),
                    Err(message) => self.send(&Reply::Error { message }),
                }
            }
            Request::OpenEditor {
                session_id,
                ipc_addr,
                auth_token,
                exchange_path,
                effect,
                param_id,
                time,
                title,
                state,
                flat,
                texts,
                input,
                layer_size,
                comp_size,
                fps,
            } => {
                let Some(e) = self.effects.get(&effect).cloned() else {
                    return self.send(&Reply::Error { message: format!("unknown effect `{effect}`") });
                };
                let open_req = OpenEditorRequest {
                    session_id: session_id.clone(),
                    ipc_addr,
                    auth_token,
                    exchange_path,
                    param_id,
                    time,
                    title,
                    state,
                    flat,
                    texts,
                    input: input.map(EditorImageRef::from),
                    layer_size,
                    comp_size,
                    fps,
                };
                match e.open_editor(&open_req) {
                    Ok(()) => self.send(&Reply::EditorOpened { session_id }),
                    Err(message) => self.send(&Reply::Error { message }),
                }
            }
            Request::Ping => self.send(&Reply::Pong),
            Request::Image { .. }
            | Request::Params { .. }
            | Request::CacheHit { .. }
            | Request::CacheSlot { .. }
            | Request::CacheStored { .. }
            | Request::CacheKey { .. } => self.send(&Reply::Error { message: "no callback is waiting for an answer".into() }),
            Request::Shutdown => Ok(()),
        }
    }

    fn render(&mut self, r: &RenderRequest) -> Result<(), String> {
        let e = self.effects.get(&r.effect).cloned().ok_or_else(|| format!("unknown effect `{}`", r.effect))?;
        if self.depth >= MAX_DEPTH {
            return Err("renders nested too deeply".into());
        }
        let exchange = self.exchange.as_mut().ok_or("no frame exchange file (hello first)")?;
        let mut pixels = exchange.read(&r.frame)?;
        let params = PluginParams { manifest: e.manifest(), flat: &r.flat, texts: &r.texts };
        let mut frame = PluginFrame {
            width: r.frame.width,
            height: r.frame.height,
            pixels: &mut pixels,
            scale: r.frame.scale,
            origin: r.frame.origin,
            layer_size: r.layer_size,
        };
        self.depth += 1;
        let result = {
            let host = Callbacks { server: RefCell::new(&mut *self), req: r };
            e.render_v2(&mut frame, &params, r.time, &host)
        };
        self.depth = self.depth.saturating_sub(1);
        result?;
        let exchange = self.exchange.as_mut().ok_or("no frame exchange file")?;
        exchange.write(&r.frame, &pixels)
    }

    /// Ask EffectCraft something during a render and wait for the answer, serving nested
    /// requests meanwhile.
    fn ask(&mut self, q: &Reply) -> Result<Request, String> {
        self.send(q)?;
        loop {
            let req = self.next_request()?.ok_or("EffectCraft closed the pipe")?;
            match req {
                Request::Image { .. }
                | Request::Params { .. }
                | Request::CacheHit { .. }
                | Request::CacheSlot { .. }
                | Request::CacheStored { .. }
                | Request::CacheKey { .. } => return Ok(req),
                Request::Shutdown => return Err("EffectCraft asked the helper to shut down".into()),
                other => self.handle(other)?,
            }
        }
    }

    fn image(&mut self, q: &Reply) -> Option<PluginImage> {
        let Ok(Request::Image { image: Some(at) }) = self.ask(q) else { return None };
        self.read_image(&at)
    }

    fn read_image(&mut self, at: &ImageRef) -> Option<PluginImage> {
        let pixels = self.exchange.as_mut()?.read(at).ok()?;
        Some(PluginImage { width: at.width, height: at.height, pixels, origin: at.origin, scale: at.scale })
    }
}

/// The [`PluginHost`] a helper's plug-in renders with: questions go back to EffectCraft.
fn unflatten_hist(flat: Option<&[u32]>) -> Option<[[u32; 256]; 5]> {
    let s = flat?;
    if s.len() != 5 * 256 {
        return None;
    }
    let mut out = [[0u32; 256]; 5];
    for (i, ch) in out.iter_mut().enumerate() {
        if let Some(src) = s.get(i * 256..(i + 1) * 256) {
            ch.copy_from_slice(src);
        }
    }
    Some(out)
}

struct Callbacks<'a, 'p> {
    server: RefCell<&'a mut Server<'p>>,
    req: &'a RenderRequest,
}

impl PluginHost for Callbacks<'_, '_> {
    fn input_at(&self, layer_time: f64) -> Option<PluginImage> {
        self.server.try_borrow_mut().ok()?.image(&Reply::InputAt { time: layer_time })
    }
    fn layer_input(&self, param_id: &str, layer_time: f64) -> Option<PluginImage> {
        self.server.try_borrow_mut().ok()?.image(&Reply::LayerInput { param: param_id.to_string(), time: layer_time })
    }
    fn params_at(&self, layer_time: f64) -> Option<(Vec<f64>, Vec<String>)> {
        match self.server.try_borrow_mut().ok()?.ask(&Reply::ParamsAt { time: layer_time }) {
            Ok(Request::Params { values }) => values,
            _ => None,
        }
    }
    fn param_key_times(&self, id: &str) -> Vec<f64> {
        self.req.key_times.get(id).cloned().unwrap_or_default()
    }

    fn frame_rate(&self) -> f64 {
        self.req.frame_rate
    }
    fn time(&self) -> f64 {
        self.req.time
    }
    fn instance_key(&self) -> u64 {
        self.req.instance
    }
    fn frame_range(&self) -> Option<(f64, f64)> {
        self.req.frame_range
    }
    fn cache_get(&self, pool: &str, key: &[u8]) -> Option<Arc<[u8]>> {
        let mut s = self.server.try_borrow_mut().ok()?;
        let Ok(Request::CacheHit { blob: Some(blob) }) = s.ask(&Reply::CacheGet { pool: pool.to_string(), key: hex_encode(key) }) else {
            return None;
        };
        let bytes = s.exchange.as_mut()?.read_bytes(blob.offset, blob.len).ok()?;
        Some(bytes.into())
    }
    fn cache_put(&self, pool: &str, key: &[u8], data: Vec<u8>, cost_us: u64) -> bool {
        const INLINE_MAX: usize = 64 * 1024;
        let Ok(mut s) = self.server.try_borrow_mut() else { return false };
        let key_hex = hex_encode(key);
        let reply = if data.len() <= INLINE_MAX {
            Reply::CachePut { pool: pool.to_string(), key: key_hex, blob: None, data_b64: Some(b64_encode(&data)), cost_us }
        } else {
            let Ok(Request::CacheSlot { blob: Some(slot) }) = s.ask(&Reply::CacheAlloc { len: data.len() as u64 }) else {
                return false;
            };
            let Some(exchange) = s.exchange.as_mut() else { return false };
            if exchange.write_bytes(slot.offset, &data).is_err() {
                return false;
            }
            Reply::CachePut { pool: pool.to_string(), key: key_hex, blob: Some(slot), data_b64: None, cost_us }
        };
        matches!(s.ask(&reply), Ok(Request::CacheStored { ok: true }))
    }
    fn cache_clear(&self, pool: &str) {
        if let Ok(mut s) = self.server.try_borrow_mut() {
            let _ = s.ask(&Reply::CacheClear { pool: pool.to_string() });
        }
    }
    fn cache_derive_key(&self, pool: &str, extra: &[u8]) -> Option<[u8; 16]> {
        let mut s = self.server.try_borrow_mut().ok()?;
        let Ok(Request::CacheKey { key: Some(hex) }) = s.ask(&Reply::CacheDeriveKey { pool: pool.to_string(), extra: hex_encode(extra) }) else {
            return None;
        };
        let bytes = hex_decode(&hex).ok()?;
        bytes.try_into().ok()
    }
}
