//! The helper protocol, version [`PROTOCOL_VERSION`] (`docs/external-helpers.md`).
//!
//! Control messages are JSON, one per line. EffectCraft writes requests ([`Request`]) to the
//! helper's stdin; the helper writes replies ([`Reply`]) to its stdout, each line starting with
//! [`MAGIC`] so that anything else a helper (or a library it loads) prints is ignored. Pixels
//! never travel over the pipe: they live in the **frame exchange file** named in
//! [`Request::Hello`] and are addressed by [`ImageRef`]s (byte offset + size).

use std::collections::BTreeMap;

use effectcraft_effects::plugin::{EditorImageRef, PluginManifest, UiDrawOp, UiEvent, UiEventResponse};
use serde::{Deserialize, Serialize};

/// The protocol version this build speaks. A helper that answers `hello` with another version
/// is not used.
pub const PROTOCOL_VERSION: u32 = 1;

/// Every reply line from a helper starts with this (anything before it on the line, and lines
/// without it, are the helper's own output and only logged).
pub const MAGIC: &str = "@ec-helper ";

/// The argument EffectCraft starts helpers with.
pub const HELPER_ARG: &str = "--effectcraft-helper";

/// The longest control line either side accepts (bytes). Hidden parameters can carry a few MB.
pub const MAX_LINE: u64 = 256 << 20;

/// The most pixels one image may have (16384 × 16384).
pub const MAX_PIXELS: u64 = 1 << 28;

/// Bytes per pixel in the exchange file: premultiplied RGBA `f32`, native byte order.
pub const PIXEL_BYTES: u64 = 16;

/// An image in the frame exchange file: `width * height` premultiplied RGBA `f32` pixels, row 0
/// on top, starting `offset` bytes into the file. `origin` and `scale` are as in
/// [`effectcraft_effects::plugin::PluginImage`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ImageRef {
    pub offset: u64,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub origin: [f64; 2],
    #[serde(default = "one")]
    pub scale: f64,
}

fn one() -> f64 {
    1.0
}

impl ImageRef {
    /// Pixels in the image, `None` when it is larger than [`MAX_PIXELS`].
    pub fn pixels(&self) -> Option<usize> {
        let n = u64::from(self.width).checked_mul(u64::from(self.height))?;
        (n <= MAX_PIXELS).then_some(n).and_then(|n| usize::try_from(n).ok())
    }
    /// Bytes the image takes in the exchange file.
    pub fn bytes(&self) -> Option<u64> {
        u64::try_from(self.pixels()?).ok()?.checked_mul(PIXEL_BYTES)
    }
}

impl From<EditorImageRef> for ImageRef {
    fn from(r: EditorImageRef) -> Self {
        ImageRef { offset: r.offset, width: r.width, height: r.height, origin: r.origin, scale: r.scale }
    }
}

impl From<ImageRef> for EditorImageRef {
    fn from(r: ImageRef) -> Self {
        EditorImageRef { offset: r.offset, width: r.width, height: r.height, origin: r.origin, scale: r.scale }
    }
}

/// A raw byte slice inside the frame exchange file (used for large plug-in cache pool entries).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobRef {
    pub offset: u64,
    pub len: u64,
}

/// One render of one effect instance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RenderRequest {
    /// The effect id (as described by the helper).
    pub effect: String,
    /// A stable id of the applied effect instance ([`effectcraft_effects::plugin::PluginHost::instance_key`]).
    pub instance: u64,
    /// Layer time, seconds.
    pub time: f64,
    /// The buffer to process in place (already padded); the result is written back to it.
    pub frame: ImageRef,
    /// The layer's size in layer pixels.
    pub layer_size: [f64; 2],
    /// Flattened parameter values (plug-in API 2 rules).
    pub flat: Vec<f64>,
    /// Text / hidden parameter strings.
    #[serde(default)]
    pub texts: Vec<String>,
    /// Stored keyframe times in layer seconds by declared parameter id. Static parameters are omitted.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub key_times: BTreeMap<String, Vec<f64>>,
    pub frame_rate: f64,
    /// The layer's source range in layer-time seconds, when it has one.
    #[serde(default)]
    pub frame_range: Option<(f64, f64)>,
}

/// EffectCraft → helper.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// First message: the protocol version and the frame exchange file to open (read + write).
    Hello { version: u32, frames: String },
    /// List the effects the helper offers → [`Reply::Effects`].
    Describe,
    /// Load more effects from a file or folder the user picked → [`Reply::Effects`] (only the
    /// new ones).
    Load { path: String },
    /// Transparent pixels to add around the buffer before [`Request::Render`] → [`Reply::Padding`].
    Padding { effect: String, instance: u64, time: f64, scale: f64, layer_size: [f64; 2], flat: Vec<f64>, texts: Vec<String> },
    /// Render → callbacks ([`Reply::InputAt`], ...) answered with [`Request::Image`] /
    /// [`Request::Params`], then [`Reply::Done`] or [`Reply::Error`].
    Render(RenderRequest),
    /// The answer to [`Reply::InputAt`] / [`Reply::LayerInput`]: the image, or `None`.
    Image { image: Option<ImageRef> },
    /// The answer to [`Reply::ParamsAt`]: flattened values and texts, or `None`.
    Params { values: Option<(Vec<f64>, Vec<String>)> },
    /// The answer to [`Reply::CacheGet`]: blob location in the exchange file, or `None`.
    CacheHit { blob: Option<BlobRef> },
    /// The answer to [`Reply::CacheAlloc`]: reserved exchange-file slice, or `None`.
    CacheSlot { blob: Option<BlobRef> },
    /// The answer to [`Reply::CachePut`] / [`Reply::CacheClear`].
    CacheStored { ok: bool },
    /// The answer to [`Reply::CacheDeriveKey`]: 32-char lowercase hex key, or `None`.
    CacheKey { key: Option<String> },
    /// The effect instance is gone; the helper may free what it keeps for it. No reply.
    Destroy { instance: u64 },
    /// Optional vector drawing callback for a `custom_ui` parameter → [`Reply::UiDraw`].
    UiDraw {
        effect: String,
        param_id: String,
        time: f64,
        size: [f32; 2],
        state: String,
        flat: Vec<f64>,
        #[serde(default)]
        texts: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        histogram: Option<Vec<u32>>,
    },
    /// Optional RGBA8 pixel callback for a `custom_ui` parameter → [`Reply::UiPixels`].
    UiPixels {
        effect: String,
        param_id: String,
        time: f64,
        width: u32,
        height: u32,
        state: String,
        flat: Vec<f64>,
        #[serde(default)]
        texts: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        histogram: Option<Vec<u32>>,
    },
    /// Optional pointer / scroll event callback for a `custom_ui` parameter → [`Reply::UiEvent`].
    UiEvent {
        effect: String,
        param_id: String,
        time: f64,
        state: String,
        event: UiEvent,
        flat: Vec<f64>,
        #[serde(default)]
        texts: Vec<String>,
    },
    /// Launch a standalone external editor window connected over its own per-session IPC endpoint
    /// and frame exchange file → [`Reply::EditorOpened`]. The helper must spawn the editor
    /// process/thread and reply immediately without blocking the main pipe.
    OpenEditor {
        session_id: String,
        ipc_addr: String,
        auth_token: String,
        exchange_path: String,
        effect: String,
        param_id: String,
        time: f64,
        title: String,
        state: String,
        flat: Vec<f64>,
        #[serde(default)]
        texts: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<ImageRef>,
        layer_size: [f64; 2],
        comp_size: [f64; 2],
        fps: f64,
    },
    /// Heartbeat → [`Reply::Pong`].
    Ping,
    /// Exit. No reply. (Closing stdin means the same.)
    Shutdown,
}

/// One effect a helper offers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RemoteEffect {
    /// The plug-in API 2 manifest (id, name, category, parameters).
    pub manifest: PluginManifest,
    /// Whether to ask [`Request::Padding`] before every render (otherwise no padding).
    #[serde(default)]
    pub padding: bool,
    /// Whether the effect provides `custom_ui` callbacks (`ui_draw` / `ui_pixels` / `ui_event`).
    #[serde(default)]
    pub custom_ui: bool,
    /// Whether the effect supports launching a standalone external editor (`open_editor`).
    #[serde(default)]
    pub external_editor: bool,
}

/// Helper → EffectCraft.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Reply {
    /// Answer to [`Request::Hello`]. `loads` lists the file extensions [`Request::Load`] accepts
    /// (`["ofx"]`), empty when the helper loads nothing on request.
    Hello {
        version: u32,
        name: String,
        #[serde(default)]
        helper_version: String,
        #[serde(default)]
        loads: Vec<String>,
    },
    Effects {
        effects: Vec<RemoteEffect>,
        #[serde(default)]
        errors: Vec<String>,
    },
    Padding {
        pixels: u32,
    },
    /// During a render: the effect's input at another layer time.
    InputAt {
        time: f64,
    },
    /// During a render: the layer chosen in a layer parameter, at a layer time.
    LayerInput {
        param: String,
        time: f64,
    },
    /// During a render: the parameter values at another layer time.
    ParamsAt {
        time: f64,
    },
    /// During a render: look up an entry in a declared plug-in cache pool.
    CacheGet {
        pool: String,
        key: String,
    },
    /// During a render: reserve a slice in the exchange file to upload a large cache blob.
    CacheAlloc {
        len: u64,
    },
    /// During a render: store an entry in a declared plug-in cache pool (either inline `data_b64`
    /// or `blob` in the exchange file).
    CachePut {
        pool: String,
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blob: Option<BlobRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data_b64: Option<String>,
        #[serde(default)]
        cost_us: u64,
    },
    /// During a render: clear RAM entries belonging to a declared plug-in cache pool.
    CacheClear {
        pool: String,
    },
    /// During a render: derive a deterministic 16-byte key (returned as 32 hex chars).
    CacheDeriveKey {
        pool: String,
        #[serde(default)]
        extra: String,
    },
    /// During a render: one-way progress notification (no reply from EffectCraft).
    Progress {
        instance: u64,
        done: u64,
        total: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// The render finished; the result is in the request's frame.
    Done,
    UiDraw {
        ops: Vec<UiDrawOp>,
    },
    UiPixels {
        #[serde(default)]
        rgba: Option<String>,
    },
    UiEvent {
        response: UiEventResponse,
    },
    /// Answer to [`Request::OpenEditor`]: the external editor has been spawned.
    EditorOpened {
        session_id: String,
    },
    /// The request failed (the helper keeps running).
    Error {
        message: String,
    },
    Pong,
}

/// Zero-dependency lowercase hex encoder for binary cache keys/salts.
pub fn hex_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for &b in input {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Zero-dependency hex decoder for binary cache keys/salts.
pub fn hex_decode(input: &str) -> Result<Vec<u8>, String> {
    if !input.len().is_multiple_of(2) {
        return Err("invalid hex length".into());
    }
    let mut out = Vec::with_capacity(input.len() / 2);
    for i in (0..input.len()).step_by(2) {
        let pair = input.get(i..i + 2).ok_or_else(|| "invalid hex slice".to_string())?;
        out.push(u8::from_str_radix(pair, 16).map_err(|_| "invalid hex byte".to_string())?);
    }
    Ok(out)
}

/// Zero-dependency standard base64 encoder for `custom_ui` RGBA8 pixel buffers.
pub fn b64_encode(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk.first().copied().unwrap_or(0);
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        let idx = [((n >> 18) & 63) as usize, ((n >> 12) & 63) as usize, ((n >> 6) & 63) as usize, (n & 63) as usize];
        out.push(T.get(idx[0]).copied().unwrap_or(b'A') as char);
        out.push(T.get(idx[1]).copied().unwrap_or(b'A') as char);
        out.push(if chunk.len() > 1 { T.get(idx[2]).copied().unwrap_or(b'A') as char } else { '=' });
        out.push(if chunk.len() > 2 { T.get(idx[3]).copied().unwrap_or(b'A') as char } else { '=' });
    }
    out
}

/// Zero-dependency standard base64 decoder for `custom_ui` RGBA8 pixel buffers.
pub fn b64_decode(input: &str) -> Result<Vec<u8>, String> {
    fn val(b: u8) -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some(u32::from(b - b'A')),
            b'a'..=b'z' => Some(u32::from(b - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(b - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !clean.len().is_multiple_of(4) {
        return Err("invalid base64 length".into());
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for q in clean.as_chunks::<4>().0 {
        let [a, b, c, d] = *q;
        let v0 = val(a).ok_or_else(|| "invalid base64 byte".to_string())?;
        let v1 = val(b).ok_or_else(|| "invalid base64 byte".to_string())?;
        let v2 = if c == b'=' { 0 } else { val(c).ok_or_else(|| "invalid base64 byte".to_string())? };
        let v3 = if d == b'=' { 0 } else { val(d).ok_or_else(|| "invalid base64 byte".to_string())? };
        let n = (v0 << 18) | (v1 << 12) | (v2 << 6) | v3;
        out.push(((n >> 16) & 0xff) as u8);
        if c != b'=' {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if d != b'=' {
            out.push((n & 0xff) as u8);
        }
    }
    Ok(out)
}

/// A reply as one protocol line (with [`MAGIC`] and the newline).
pub fn reply_line(r: &Reply) -> Result<String, String> {
    serde_json::to_string(r).map(|s| format!("{MAGIC}{s}\n")).map_err(|e| e.to_string())
}

/// A request as one protocol line (with the newline).
pub fn request_line(r: &Request) -> Result<String, String> {
    serde_json::to_string(r).map(|s| format!("{s}\n")).map_err(|e| e.to_string())
}

/// Parse a helper output line: `Some` for a protocol line (after [`MAGIC`]), `None` for other
/// output.
pub fn parse_reply(line: &str) -> Option<Result<Reply, String>> {
    let at = line.find(MAGIC)?;
    let json = line.get(at + MAGIC.len()..)?.trim_end();
    Some(serde_json::from_str(json).map_err(|e| format!("bad reply from helper: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_round_trip_and_other_output_is_ignored() {
        let r = Reply::InputAt { time: 1.5 };
        let line = reply_line(&r).unwrap();
        assert_eq!(parse_reply(&line).unwrap().unwrap(), r);
        // A plug-in that printed without a newline doesn't break the protocol line.
        assert_eq!(parse_reply(&format!("loading...{line}")).unwrap().unwrap(), r);
        assert!(parse_reply("plug-in chatter").is_none());
        assert!(parse_reply("@ec-helper {nope").unwrap().is_err());
    }

    #[test]
    fn progress_reply_parses_with_and_without_message() {
        let with_msg = r#"@ec-helper {"op":"progress","instance":7,"done":12,"total":120,"message":"AI 预缓存中 (12/120)"}"#;
        assert_eq!(
            parse_reply(with_msg).unwrap().unwrap(),
            Reply::Progress { instance: 7, done: 12, total: 120, message: Some("AI 预缓存中 (12/120)".into()) }
        );
        let without_msg = r#"@ec-helper {"op":"progress","instance":9,"done":0,"total":0}"#;
        assert_eq!(parse_reply(without_msg).unwrap().unwrap(), Reply::Progress { instance: 9, done: 0, total: 0, message: None });
        let round_trip = reply_line(&Reply::Progress { instance: 7, done: 5, total: 10, message: None }).unwrap();
        assert!(!round_trip.contains("message"));
        assert_eq!(parse_reply(&round_trip).unwrap().unwrap(), Reply::Progress { instance: 7, done: 5, total: 10, message: None });
    }

    #[test]
    fn image_sizes_are_checked() {
        let r = ImageRef { offset: 0, width: 4, height: 2, origin: [0.0; 2], scale: 1.0 };
        assert_eq!(r.bytes(), Some(128));
        assert_eq!(ImageRef { width: u32::MAX, height: u32::MAX, ..r }.pixels(), None);
    }

    #[test]
    fn protocol_version_and_legacy_remote_effect_stay_compatible() {
        assert_eq!(PROTOCOL_VERSION, 1);
        let legacy = r#"{"manifest":{"api":2,"id":"org.legacy.fx","name":"Legacy","category":"Test","params":[]},"padding":false}"#;
        let parsed: RemoteEffect = serde_json::from_str(legacy).unwrap();
        assert!(!parsed.custom_ui);
        assert!(!parsed.external_editor);
    }

    #[test]
    fn open_editor_request_and_reply_round_trip() {
        let input = ImageRef { offset: 0, width: 16, height: 8, origin: [1.0, 2.0], scale: 0.5 };
        let req = Request::OpenEditor {
            session_id: "ed-1".into(),
            ipc_addr: "unix:///tmp/ed-1.sock".into(),
            auth_token: "deadbeef".into(),
            exchange_path: "/dev/shm/ed-1.frames".into(),
            effect: "org.test.looks".into(),
            param_id: "editor".into(),
            time: 1.25,
            title: "Looks — Editor".into(),
            state: "{}".into(),
            flat: vec![0.5, 1.0],
            texts: vec!["preset".into()],
            input: Some(input),
            layer_size: [1920.0, 1080.0],
            comp_size: [1920.0, 1080.0],
            fps: 24.0,
        };
        let line = request_line(&req).unwrap();
        let decoded: Request = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(decoded, req);

        let no_input = Request::OpenEditor {
            session_id: "ed-1".into(),
            ipc_addr: "unix:///tmp/ed-1.sock".into(),
            auth_token: "deadbeef".into(),
            exchange_path: "/dev/shm/ed-1.frames".into(),
            effect: "org.test.looks".into(),
            param_id: "editor".into(),
            time: 1.25,
            title: "Looks — Editor".into(),
            state: "{}".into(),
            flat: vec![0.5, 1.0],
            texts: vec!["preset".into()],
            input: None,
            layer_size: [1920.0, 1080.0],
            comp_size: [1920.0, 1080.0],
            fps: 24.0,
        };
        let no_input_line = request_line(&no_input).unwrap();
        assert!(!no_input_line.contains("\"input\""));
        assert_eq!(serde_json::from_str::<Request>(no_input_line.trim()).unwrap(), no_input);

        let reply = Reply::EditorOpened { session_id: "ed-1".into() };
        let reply_s = reply_line(&reply).unwrap();
        assert_eq!(parse_reply(&reply_s).unwrap().unwrap(), reply);
    }
}
