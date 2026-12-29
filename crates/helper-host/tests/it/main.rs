//! The helper protocol end to end against a fake helper, written in safe Rust with
//! [`effectcraft_helper_host::serve`]. This binary is both sides: started with
//! `--effectcraft-helper` it is the helper, otherwise it runs the checks, starting itself as
//! the helper. (`harness = false`: libtest would reject the helper argument.)

mod video;

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use effectcraft_effects::plugin::{
    EffectPlugin, OpenEditorRequest, PluginFrame, PluginHost, PluginImage, PluginManifest, PluginParam, PluginParamKind, PluginParams, UiParamUpdate, plugin,
};
use effectcraft_helper_host::editor_session::{EditorClient, EditorEndpoint, EditorEvent, EditorToHost, HostToEditor, SessionExchange};
use effectcraft_helper_host::frames::Exchange;
use effectcraft_helper_host::protocol::{HELPER_ARG, ImageRef, PROTOCOL_VERSION, RemoteEffect, Reply, reply_line};
use effectcraft_helper_host::serve::{Provider, serve};

fn manifest(id: &str, params: Vec<PluginParam>) -> PluginManifest {
    PluginManifest {
        api: 2,
        id: id.into(),
        name: id.rsplit('.').next().unwrap_or(id).into(),
        category: "Helper Test".into(),
        version: "1".into(),
        author: String::new(),
        description: String::new(),
        overlay: false,
        margin: 0,
        cache: Default::default(),
        params,
    }
}

fn amount() -> PluginParam {
    PluginParam {
        id: "amount".into(),
        name: "Amount".into(),
        group: String::new(),
        kind: PluginParamKind::Slider { default: 1.0, min: 0.0, max: 1.0, slider_min: None, slider_max: None, decimals: 2, integer: false },
    }
}

/// What each fake effect does.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// RGB → amount·(1 − RGB).
    Invert,
    /// Asks for 3 pixels of padding; fills the frame with its padding as red.
    Pad,
    /// Replaces the frame with the input one frame earlier, and puts `amount` from
    /// `params_at(0)` in alpha of pixel 0.
    Echo,
    /// Exits the process mid-render.
    Crash,
    /// Asks for the parameters before 0 (an answer far larger than a pipe holds), then never
    /// reads it or answers.
    Hang,
    /// Writes a long line of bytes that aren't UTF-8 to stderr, then more, then inverts.
    Noisy,
    /// Emits `progress` notifications before and after an `input_at` callback, then completes.
    Progress,
    /// Round-trips `cache_derive_key`, inline and exchange-backed `cache_put`/`cache_get`, and `cache_clear`.
    CacheTest,
    /// Simulates a 94-frame `mos.cutout` precache loop using `input_at` + Chinese `progress`.
    MultiFramePrecache,
    /// Emits `progress` periodically for longer than `render_timeout` without `input_at`.
    ProgressKeepalive,
    /// Emits `progress`, then returns a normal `Err` (helper stays alive).
    ErrorWithProgress,
    /// Spawns a sleeping grandchild process (writing its PID to the `pidfile` text param).
    SpawnGrandchild,
    /// Declares `externalEditor: true` and spawns a mock standalone editor thread talking over the
    /// per-session IPC endpoint and `Exchange` file without blocking the main render pipe.
    ExternalEditor,
}

struct Fake {
    m: PluginManifest,
    kind: Kind,
}

impl EffectPlugin for Fake {
    fn manifest(&self) -> &PluginManifest {
        &self.m
    }
    fn render(&self, _: &mut PluginFrame, _: &PluginParams, _: f64) -> Result<(), String> {
        Err("needs render_v2".into())
    }
    fn padding(&self, _: &PluginParams, _: f64, _: f64, _: [f64; 2], _: u64) -> u32 {
        if self.kind == Kind::Pad { 3 } else { 0 }
    }
    fn render_v2(&self, frame: &mut PluginFrame, params: &PluginParams, _time: f64, host: &dyn PluginHost) -> Result<(), String> {
        match self.kind {
            Kind::Invert => {
                let a = params.f("amount") as f32;
                for p in frame.pixels.iter_mut() {
                    for c in &mut p[..3] {
                        *c = a * (1.0 - *c);
                    }
                }
            }
            Kind::Pad => frame.pixels.iter_mut().for_each(|p| *p = [3.0, 0.0, 0.0, 1.0]),
            Kind::Echo => {
                if host.param_key_times("amount") != [-0.125, 0.375, 0.9] || !host.param_key_times("unknown").is_empty() {
                    return Err("incorrect parameter keyframe times".into());
                }
                let prev = host.input_at(host.time() - 1.0 / host.frame_rate()).ok_or("no input at the previous frame")?;
                if prev.pixels.len() != frame.pixels.len() {
                    return Err("previous frame has another size".into());
                }
                frame.pixels.copy_from_slice(&prev.pixels);
                let (flat, _) = host.params_at(0.0).ok_or("no params at 0")?;
                if let (Some(p), Some(a)) = (frame.pixels.first_mut(), flat.first()) {
                    p[3] = *a as f32;
                }
            }
            Kind::Crash => {
                let mut out = std::io::stdout();
                let _ = out.write_all(
                    reply_line(&Reply::Progress { instance: host.instance_key(), done: 1, total: 10, message: Some("about to crash".into()) })?.as_bytes(),
                );
                let _ = out.flush();
                std::thread::sleep(Duration::from_millis(30));
                std::process::exit(3);
            }
            Kind::Hang => {
                let mut out = std::io::stdout();
                out.write_all(reply_line(&Reply::ParamsAt { time: -1.0 })?.as_bytes()).and_then(|_| out.flush()).map_err(|e| e.to_string())?;
                std::thread::sleep(Duration::from_secs(3600));
            }
            Kind::Noisy => {
                let mut err = std::io::stderr();
                let mut junk = vec![0xffu8; 1 << 20];
                junk.push(b'\n');
                err.write_all(&junk).map_err(|e| format!("stderr: {e}"))?;
                // EffectCraft must still be reading.
                std::thread::sleep(Duration::from_millis(300));
                err.write_all(b"still talking\n").map_err(|e| format!("stderr: {e}"))?;
                frame.pixels.iter_mut().for_each(|p| *p = [1.0, 0.0, 0.0, 1.0]);
            }
            Kind::Progress => {
                let mut out = std::io::stdout();
                let inst = host.instance_key();
                let emit = |out: &mut std::io::Stdout, done: u64, total: u64, message: Option<&str>| -> Result<(), String> {
                    out.write_all(reply_line(&Reply::Progress { instance: inst, done, total, message: message.map(str::to_string) })?.as_bytes())
                        .and_then(|_| out.flush())
                        .map_err(|e| e.to_string())
                };
                emit(&mut out, 1, 3, Some("AI 预缓存中 (1/3)"))?;
                let prev = host.input_at(host.time() - 1.0 / host.frame_rate()).ok_or("no input during progress")?;
                emit(&mut out, 2, 3, Some("AI 预缓存中 (2/3)"))?;
                std::thread::sleep(Duration::from_millis(120));
                emit(&mut out, 3, 3, None)?;
                frame.pixels.copy_from_slice(&prev.pixels);
            }
            Kind::CacheTest => {
                let key = host.cache_derive_key("depth", b"pass1").ok_or("cache_derive_key returned None")?;
                // Small inline blob (< 64 KiB).
                let small = vec![42u8; 16];
                if !host.cache_put("depth", &key, small.clone(), 500) {
                    return Err("inline cache_put failed".into());
                }
                let got_small = host.cache_get("depth", &key).ok_or("inline cache_get missed")?;
                if got_small.as_ref() != small.as_slice() {
                    return Err("inline cache_get mismatch".into());
                }
                // Large exchange-backed blob (> 64 KiB).
                let big = vec![99u8; 96 * 1024];
                if !host.cache_put("depth", b"big", big.clone(), 2000) {
                    return Err("exchange cache_put failed".into());
                }
                let got_big = host.cache_get("depth", b"big").ok_or("exchange cache_get missed")?;
                if got_big.as_ref() != big.as_slice() {
                    return Err("exchange cache_get mismatch".into());
                }
                host.cache_clear("depth");
                if host.cache_get("depth", &key).is_some() {
                    return Err("cache_clear did not clear pool".into());
                }
                frame.pixels.iter_mut().for_each(|p| *p = [0.25, 0.75, 0.5, 1.0]);
            }
            Kind::MultiFramePrecache => {
                let mut out = std::io::stdout();
                let inst = host.instance_key();
                let fps = host.frame_rate().max(1.0);
                let dt = 1.0 / fps;
                let start = host.frame_range().map_or(0.0, |(s, _)| s);
                let total = 94u64;
                for i in 0..total {
                    let t = start + i as f64 * dt;
                    let img = host.input_at(t).ok_or_else(|| format!("input_at({t:.6}) returned None at frame {i}"))?;
                    if img.pixels.len() != frame.pixels.len() {
                        return Err(format!("frame {i} size mismatch: {} vs {}", img.pixels.len(), frame.pixels.len()));
                    }
                    let got = img.pixels[0][0];
                    let want = t as f32;
                    if (got - want).abs() > 1e-5 {
                        return Err(format!("frame {i} pixel mismatch: got {got}, want {want}"));
                    }
                    let done = i + 1;
                    let msg = format!("AI 预缓存中 ({done}/{total} · 命中 0 / 新算 {done})");
                    out.write_all(reply_line(&Reply::Progress { instance: inst, done, total, message: Some(msg) })?.as_bytes())
                        .and_then(|_| out.flush())
                        .map_err(|e| e.to_string())?;
                    std::thread::sleep(Duration::from_millis(3));
                }
                frame.pixels.iter_mut().for_each(|p| *p = [0.0, 1.0, 0.25, 1.0]);
            }
            Kind::ProgressKeepalive => {
                let mut out = std::io::stdout();
                let inst = host.instance_key();
                let steps = 12u64;
                for i in 1..=steps {
                    out.write_all(
                        reply_line(&Reply::Progress { instance: inst, done: i, total: steps, message: Some(format!("keepalive {i}/{steps}")) })?.as_bytes(),
                    )
                    .and_then(|_| out.flush())
                    .map_err(|e| e.to_string())?;
                    std::thread::sleep(Duration::from_millis(300));
                }
                frame.pixels.iter_mut().for_each(|p| *p = [0.1, 0.2, 0.9, 1.0]);
            }
            Kind::ErrorWithProgress => {
                let mut out = std::io::stdout();
                let inst = host.instance_key();
                out.write_all(reply_line(&Reply::Progress { instance: inst, done: 1, total: 5, message: Some("failing soon".into()) })?.as_bytes())
                    .and_then(|_| out.flush())
                    .map_err(|e| e.to_string())?;
                std::thread::sleep(Duration::from_millis(40));
                return Err("simulated error after progress".into());
            }
            Kind::SpawnGrandchild => {
                let pidfile = params.text("pidfile");
                let exe = std::env::current_exe().map_err(|e| e.to_string())?;
                let child = std::process::Command::new(exe)
                    .arg("--sleep-child")
                    .arg(pidfile)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .map_err(|e| format!("spawn grandchild: {e}"))?;
                let _ = child.id();
                // Deliberately leak child handle (simulating `OnceLock` worker never dropped on SIGKILL).
                std::mem::forget(child);
                frame.pixels.iter_mut().for_each(|p| *p = [0.3, 0.4, 0.5, 1.0]);
            }
            Kind::ExternalEditor => {
                // Render still runs independently on the main pipe.
                frame.pixels.iter_mut().for_each(|p| *p = [0.2, 0.6, 0.8, 1.0]);
            }
        }
        Ok(())
    }

    fn open_editor(&self, req: &OpenEditorRequest) -> Result<(), String> {
        if self.kind != Kind::ExternalEditor {
            return Err("this plug-in does not provide an external editor".into());
        }
        let req = req.clone();
        std::thread::Builder::new()
            .name("fake-ext-editor".into())
            .spawn(move || {
                let Ok(mut client) = EditorClient::connect(&req.ipc_addr) else { return };
                if client.hello(&req.session_id, &req.auth_token).is_err() {
                    return;
                }
                let _ = client.set_read_timeout(Some(Duration::from_secs(5)));
                let Ok(mut ex) = Exchange::open(std::path::Path::new(&req.exchange_path)) else { return };
                if let Some(input) = req.input {
                    let Ok(px) = ex.read(&ImageRef::from(input)) else { return };
                    if px.is_empty() || (px[0][0] - 0.25).abs() > 1e-5 {
                        return;
                    }
                }
                if client.send(&EditorToHost::RequestFrame { time: Some(0.5), max_dim: Some(64) }).is_err() {
                    return;
                }
                let Ok(Some(HostToEditor::FrameReady { time, image, .. })) = client.recv() else { return };
                if (time - 0.5).abs() > 1e-6 {
                    return;
                }
                let Ok(px) = ex.read(&image) else { return };
                if px.is_empty() || (px[0][0] - 0.5).abs() > 1e-5 {
                    return;
                }
                let _ = client.send(&EditorToHost::PreviewParams {
                    set_params: vec![UiParamUpdate { id: "amount".into(), value: serde_json::json!(0.4) }],
                    merge_key: Some("drag".into()),
                });
                let _ = client.recv(); // Focus or ParamsChanged
                if req.state == "cancel" {
                    let _ = client.send(&EditorToHost::Cancel {});
                } else {
                    let _ = client.send(&EditorToHost::Commit { set_params: vec![UiParamUpdate { id: "amount".into(), value: serde_json::json!(0.9) }] });
                }
                let _ = client.send(&EditorToHost::Closed {});
            })
            .map(|_| ())
            .map_err(|e| format!("spawn mock editor: {e}"))
    }
}

struct FakeProvider;

impl Provider for FakeProvider {
    fn name(&self) -> String {
        "Fake".into()
    }
    fn effects(&mut self) -> (Vec<Arc<dyn EffectPlugin>>, Vec<String>) {
        let v: Vec<Arc<dyn EffectPlugin>> = [
            ("invert", Kind::Invert),
            ("pad", Kind::Pad),
            ("echo", Kind::Echo),
            ("crash", Kind::Crash),
            ("hang", Kind::Hang),
            ("noisy", Kind::Noisy),
            ("progress", Kind::Progress),
            ("cache_test", Kind::CacheTest),
            ("multi_frame_precache", Kind::MultiFramePrecache),
            ("progress_keepalive", Kind::ProgressKeepalive),
            ("error_with_progress", Kind::ErrorWithProgress),
            ("spawn_grandchild", Kind::SpawnGrandchild),
            ("external_editor", Kind::ExternalEditor),
        ]
        .into_iter()
        .map(|(n, kind)| {
            let mut params = vec![amount()];
            if kind == Kind::SpawnGrandchild {
                params.push(PluginParam {
                    id: "pidfile".into(),
                    name: "Pidfile".into(),
                    group: String::new(),
                    kind: PluginParamKind::Text { default: String::new() },
                });
            }
            if kind == Kind::ExternalEditor {
                params.push(PluginParam {
                    id: "editor".into(),
                    name: "Editor".into(),
                    group: String::new(),
                    kind: PluginParamKind::CustomUi {
                        default: "commit".into(),
                        height: 80.0,
                        expanded: false,
                        popout: true,
                        popout_size: None,
                        external_editor: true,
                    },
                });
            }
            let mut m = manifest(&format!("org.test.helper.{n}"), params);
            if kind == Kind::CacheTest {
                m.cache.pools.push(effectcraft_effects::plugin::PluginCachePoolSpec {
                    name: "depth".into(),
                    persist: false,
                    max_mb: 0,
                    params: vec!["amount".into()],
                    depends_on_input: false,
                    depends_on_time: false,
                    per_instance: true,
                });
            }
            Arc::new(Fake { m, kind }) as Arc<dyn EffectPlugin>
        })
        .collect();
        (v, vec!["fake helper: a warning".into()])
    }
}

/// The host side of a render in these checks: the input at any time is a flat grey of that
/// time; with `nest`, asking for the input renders `invert` through the same helper first.
struct TestHost {
    w: u32,
    h: u32,
    nest: bool,
    fps: f64,
    range: Option<(f64, f64)>,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl Default for TestHost {
    fn default() -> Self {
        Self { w: 2, h: 2, nest: false, fps: 10.0, range: None, cancel: None }
    }
}

impl PluginHost for TestHost {
    fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
    }

    fn input_at(&self, t: f64) -> Option<PluginImage> {
        let mut pixels = vec![[t as f32, t as f32, t as f32, 1.0]; (self.w * self.h) as usize];
        if self.nest {
            let inv = plugin("org.test.helper.invert")?;
            let m = inv.manifest().clone();
            let mut f =
                PluginFrame { width: self.w, height: self.h, pixels: &mut pixels, scale: 1.0, origin: [0.0; 2], layer_size: [self.w as f64, self.h as f64] };
            inv.render_v2(&mut f, &PluginParams { manifest: &m, flat: &[1.0], texts: &[] }, t, &TestHost { nest: false, cancel: None, ..*self }).ok()?;
        }
        Some(PluginImage { width: self.w, height: self.h, pixels, origin: [0.0; 2], scale: 1.0 })
    }
    fn layer_input(&self, _: &str, _: f64) -> Option<PluginImage> {
        None
    }
    fn params_at(&self, t: f64) -> Option<(Vec<f64>, Vec<String>)> {
        // Before 0: megabytes, far more than a pipe holds (see `Kind::Hang`).
        if t < 0.0 {
            return Some((vec![0.5; 1 << 20], vec![]));
        }
        Some((vec![0.25], vec![]))
    }
    fn param_key_times(&self, id: &str) -> Vec<f64> {
        if id == "amount" { vec![-0.125, 0.375, 0.9] } else { Vec::new() }
    }

    fn frame_rate(&self) -> f64 {
        self.fps
    }
    fn time(&self) -> f64 {
        1.0
    }
    fn instance_key(&self) -> u64 {
        7
    }
    fn frame_range(&self) -> Option<(f64, f64)> {
        self.range
    }
    fn cache_get(&self, pool: &str, key: &[u8]) -> Option<Arc<[u8]>> {
        let m = plugin("org.test.helper.cache_test")?;
        effectcraft_effects::plugin_cache::get(m.manifest(), pool, self.instance_key(), key)
    }
    fn cache_put(&self, pool: &str, key: &[u8], data: Vec<u8>, cost_us: u64) -> bool {
        let Some(m) = plugin("org.test.helper.cache_test") else { return false };
        effectcraft_effects::plugin_cache::put(m.manifest(), pool, self.instance_key(), key, data, cost_us)
    }
    fn cache_clear(&self, pool: &str) {
        if let Some(m) = plugin("org.test.helper.cache_test") {
            effectcraft_effects::plugin_cache::clear_pool(m.manifest(), pool, self.instance_key());
        }
    }
    fn cache_derive_key(&self, pool: &str, extra: &[u8]) -> Option<[u8; 16]> {
        let m = plugin("org.test.helper.cache_test")?;
        let spec = m.manifest().cache.pool(pool)?;
        let params = PluginParams { manifest: m.manifest(), flat: &[1.0], texts: &[] };
        Some(effectcraft_effects::plugin_cache::derive_pool_key(m.manifest(), spec, self.w, self.h, 1.0, None, 1.0, &params, extra))
    }
}

fn render(id: &str, pixels: &mut Vec<[f32; 4]>, w: u32, h: u32, amount: f64, nest: bool) -> Result<(), String> {
    let p = plugin(id).ok_or_else(|| format!("{id} is not registered"))?;
    let m = p.manifest().clone();
    let params = PluginParams { manifest: &m, flat: &[amount], texts: &[] };
    let host = TestHost { w, h, nest, ..Default::default() };
    let pad = p.padding(&params, 1.0, 1.0, [w as f64, h as f64], 7);
    let (w, h) = (w + 2 * pad, h + 2 * pad);
    pixels.resize((w * h) as usize, [0.0; 4]);
    let mut f = PluginFrame { width: w, height: h, pixels, scale: 1.0, origin: [pad as f64; 2], layer_size: [w as f64, h as f64] };
    p.render_v2(&mut f, &params, 1.0, &host)
}

fn check(name: &str, ok: bool, detail: impl std::fmt::Debug) -> bool {
    println!("{} {name}{}", if ok { "ok  " } else { "FAIL" }, if ok { String::new() } else { format!(": {detail:?}") });
    ok
}

fn run_checks() -> bool {
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => return check("current exe", false, e),
    };
    let state = std::env::temp_dir().join(format!("ec-fake-helper-state-{}", std::process::id()));
    effectcraft_helper_host::blocklist::set_state_dir(state.clone());
    let mut all = true;

    // Discovery + describe.
    all &= check("protocol version stays 1", PROTOCOL_VERSION == 1, PROTOCOL_VERSION);
    let legacy_manifest: Result<RemoteEffect, _> =
        serde_json::from_str(r#"{"manifest":{"api":2,"id":"org.old.fx","name":"Old","category":"Test","params":[]},"padding":false}"#);
    all &= check(
        "legacy RemoteEffect without externalEditor parses",
        legacy_manifest.as_ref().is_ok_and(|e| !e.custom_ui && !e.external_editor),
        &legacy_manifest,
    );

    let r = effectcraft_helper_host::scan_paths(std::slice::from_ref(&exe), false);
    let loaded = r["loaded"].as_array().map_or(0, Vec::len);
    all &= check("scan registers the helper's effects", loaded == 13, &r);
    all &= check("helper warnings are reported", r["errors"].to_string().contains("a warning"), &r);
    all &= check(
        "a second scan doesn't start it twice",
        effectcraft_helper_host::scan_paths(std::slice::from_ref(&exe), false)["helpers"].as_array().is_some_and(Vec::is_empty),
        "",
    );
    let list = effectcraft_helper_host::list();
    all &= check("list names the helper", list["helpers"][0]["name"] == "Fake" && list["helpers"][0]["running"] == true, &list);

    // Plain render through the exchange file.
    let mut px = vec![[0.25, 0.5, 1.0, 1.0]; 6];
    let r = render("org.test.helper.invert", &mut px, 3, 2, 1.0, false);
    all &= check("invert renders", r.is_ok() && px.iter().all(|p| (p[0] - 0.75).abs() < 1e-6 && p[2].abs() < 1e-6 && p[3] == 1.0), (&r, &px));

    // Output on stderr that isn't text, in long lines, is drained, so the helper never blocks on it
    // or loses its stderr.
    let mut px = vec![[0.0; 4]; 4];
    let r = render("org.test.helper.noisy", &mut px, 2, 2, 1.0, false);
    all &= check("a helper's stderr is drained whatever it holds", r.is_ok() && px[0] == [1.0, 0.0, 0.0, 1.0], &r);

    // Padding.
    let mut px = vec![[0.0; 4]; 4];
    let r = render("org.test.helper.pad", &mut px, 2, 2, 1.0, false);
    all &= check("padding grows the frame", r.is_ok() && px.len() == 64 && px[0][0] == 3.0, (&r, px.len()));

    // Callbacks: the input at another time and parameters at another time.
    let mut px = vec![[0.0; 4]; 4];
    let r = render("org.test.helper.echo", &mut px, 2, 2, 1.0, false);
    all &= check("input_at / params_at and parameter keyframe times round-trip", r.is_ok() && (px[1][0] - 0.9).abs() < 1e-6 && px[0][3] == 0.25, (&r, &px));

    // Nested: answering input_at renders another effect of the same helper.
    let mut px = vec![[0.0; 4]; 4];
    let r = render("org.test.helper.echo", &mut px, 2, 2, 1.0, true);
    all &= check("nested renders through one helper", r.is_ok() && (px[1][0] - 0.1).abs() < 1e-5, (&r, &px));

    // Cache pool callbacks: derive_key, inline put/get, exchange-backed large put/get, and clear.
    let mut px = vec![[0.0; 4]; 4];
    let r = render("org.test.helper.cache_test", &mut px, 2, 2, 1.0, false);
    all &= check("helper cache pool callbacks round-trip", r.is_ok() && px[0] == [0.25, 0.75, 0.5, 1.0], (&r, &px));

    // Asynchronous progress notifications during render + callback loop, cleared on completion.
    let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    effectcraft_helper_host::set_progress_wake(Arc::new(move || {
        wakes_cb.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }));
    let seen_mid = Arc::new(std::sync::Mutex::new(None));
    let seen_mid_bg = Arc::clone(&seen_mid);
    let watcher = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if let Some(p) = effectcraft_helper_host::plugin_progress(7) {
                *seen_mid_bg.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let mut px = vec![[0.0; 4]; 4];
    let r = render("org.test.helper.progress", &mut px, 2, 2, 1.0, false);
    let _ = watcher.join();
    let mid = seen_mid.lock().unwrap_or_else(|e| e.into_inner()).clone();
    all &= check(
        "progress notifications update mid-render without breaking callbacks and clear on done",
        r.is_ok()
            && (px[0][0] - 0.9).abs() < 1e-6
            && mid.is_some()
            && effectcraft_helper_host::plugin_progress(7).is_none()
            && wakes.load(std::sync::atomic::Ordering::Relaxed) >= 2,
        (&r, &mid, effectcraft_helper_host::plugin_progress(7), wakes.load(std::sync::atomic::Ordering::Relaxed)),
    );

    // 94-frame precache simulation (256x256 = 1 MiB/frame) with Chinese progress messages and throttling.
    wakes.store(0, std::sync::atomic::Ordering::Relaxed);
    let seen_zh = Arc::new(std::sync::Mutex::new(None));
    let seen_zh_bg = Arc::clone(&seen_zh);
    let zh_watcher = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if let Some(p) = effectcraft_helper_host::plugin_progress(7)
                && p.message.as_deref().is_some_and(|m| m.contains("AI 预缓存中"))
            {
                *seen_zh_bg.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    let r = plugin("org.test.helper.multi_frame_precache").ok_or_else(|| "missing multi_frame_precache".to_string()).and_then(|p| {
        let m = p.manifest().clone();
        let (w, h) = (256u32, 256u32);
        let mut px = vec![[0.0; 4]; (w * h) as usize];
        let mut f = PluginFrame { width: w, height: h, pixels: &mut px, scale: 1.0, origin: [0.0; 2], layer_size: [w as f64, h as f64] };
        let host = TestHost { w, h, nest: false, fps: 30.0, range: Some((0.0, 93.0 / 30.0)), cancel: None };
        p.render_v2(&mut f, &PluginParams { manifest: &m, flat: &[1.0], texts: &[] }, 0.0, &host)?;
        Ok(px[0])
    });
    let _ = zh_watcher.join();
    let zh = seen_zh.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let wake_count = wakes.load(std::sync::atomic::Ordering::Relaxed);
    all &= check(
        "94-frame input_at precache completes without dropped frames, throttles wakes, and clears Chinese progress",
        r == Ok([0.0, 1.0, 0.25, 1.0]) && zh.is_some() && (2..94).contains(&wake_count) && effectcraft_helper_host::plugin_progress(7).is_none(),
        (&r, &zh, wake_count, effectcraft_helper_host::plugin_progress(7)),
    );

    // Error after progress clears progress and leaves the helper running.
    let mut px = vec![[0.5; 4]; 4];
    let r = render("org.test.helper.error_with_progress", &mut px, 2, 2, 1.0, false);
    all &= check(
        "error reply clears progress without crashing helper",
        r.as_ref().is_err_and(|e| e.contains("simulated error")) && effectcraft_helper_host::plugin_progress(7).is_none(),
        (&r, effectcraft_helper_host::plugin_progress(7)),
    );

    // Destroy clears progress explicitly.
    effectcraft_helper_host::set_plugin_progress(99, 1, 10, Some("stale".into()));
    effectcraft_helper_host::destroy_instance(99);
    all &= check("destroy_instance clears progress", effectcraft_helper_host::plugin_progress(99).is_none(), "");

    // Progress keepalive exceeds render_timeout (3s) without killing the helper, and a cancelled
    // waiter stops waiting promptly without running on the helper.
    let cancel_waiter = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_trigger = Arc::clone(&cancel_waiter);
    let waiter_handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        let start = std::time::Instant::now();
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            cancel_trigger.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let r = plugin("org.test.helper.invert").ok_or("missing invert".to_string()).and_then(|p| {
            let m = p.manifest().clone();
            let mut px = vec![[0.0; 4]; 4];
            let mut f = PluginFrame { width: 2, height: 2, pixels: &mut px, scale: 1.0, origin: [0.0; 2], layer_size: [2.0; 2] };
            let host = TestHost { w: 2, h: 2, nest: false, fps: 30.0, range: None, cancel: Some(cancel_waiter) };
            p.render_v2(&mut f, &PluginParams { manifest: &m, flat: &[1.0], texts: &[] }, 0.0, &host)
        });
        let _ = stopper.join();
        (r, start.elapsed())
    });
    let mut px = vec![[0.0; 4]; 4];
    let keepalive_res = render("org.test.helper.progress_keepalive", &mut px, 2, 2, 1.0, false);
    let (waiter_res, waiter_elapsed) = waiter_handle.join().unwrap_or((Err("waiter panicked".into()), Duration::from_secs(99)));
    all &= check("progress keepalive prevents render timeout", keepalive_res.is_ok() && px[0] == [0.1, 0.2, 0.9, 1.0], (&keepalive_res, px[0]));
    all &= check(
        "cancelled waiter leaves take_turn promptly",
        waiter_res.as_ref().is_err_and(|e| e.contains("cancelled")) && waiter_elapsed < Duration::from_secs(1),
        (&waiter_res, waiter_elapsed),
    );

    // Several threads at once share the helper.
    let threads: Vec<_> = (0..4)
        .map(|i| {
            std::thread::spawn(move || {
                let mut px = vec![[0.0, 0.0, 0.0, 1.0]; 16];
                render("org.test.helper.invert", &mut px, 4, 4, 0.5, false).map(|_| (i, px[0][0]))
            })
        })
        .collect();
    let results: Vec<_> = threads.into_iter().map(|t| t.join().map_err(|_| "thread panicked".to_string()).and_then(|r| r)).collect();
    all &= check("concurrent renders", results.iter().all(|r| matches!(r, Ok((_, v)) if (*v - 0.5).abs() < 1e-6)), &results);

    // A crash mid-render is an error, the frame is untouched, progress is cleared, and the helper comes back.
    let mut px = vec![[0.5; 4]; 4];
    let r = render("org.test.helper.crash", &mut px, 2, 2, 1.0, false);
    all &= check(
        "a crashing helper is an error and clears progress",
        r.as_ref().is_err_and(|e| e.contains("helper")) && px.iter().all(|p| *p == [0.5; 4]) && effectcraft_helper_host::plugin_progress(7).is_none(),
        (&r, effectcraft_helper_host::plugin_progress(7)),
    );
    let mut px = vec![[0.0, 0.0, 0.0, 1.0]; 4];
    let r = render("org.test.helper.invert", &mut px, 2, 2, 1.0, false);
    all &= check("the helper restarts for the next render", r.is_ok() && px[0][0] == 1.0, &r);
    // A render that starts the stopped helper itself (no padding request first) succeeds.
    effectcraft_helper_host::stop_all();
    let r = plugin("org.test.helper.invert").ok_or("invert is not registered").and_then(|p| {
        let m = p.manifest().clone();
        let mut px = vec![[0.0, 0.0, 0.0, 1.0]; 4];
        let mut f = PluginFrame { width: 2, height: 2, pixels: &mut px, scale: 1.0, origin: [0.0; 2], layer_size: [2.0; 2] };
        let host = TestHost { w: 2, h: 2, nest: false, ..Default::default() };
        p.render_v2(&mut f, &PluginParams { manifest: &m, flat: &[1.0], texts: &[] }, 1.0, &host).map_err(|_| "render failed")?;
        Ok(px[0][0])
    });
    all &= check("a stopped helper restarts for a render without padding", r == Ok(1.0), r);

    // External Editor Session round-trip across the real helper subprocess + independent socket + Exchange.
    for mode in ["commit", "cancel"] {
        let mut ok = false;
        let detail;
        if let Some(p) = plugin("org.test.helper.external_editor") {
            let ep = EditorEndpoint::create(Arc::new(|| {})).ok();
            let sx = SessionExchange::create().ok();
            if let (Some(ep), Some(mut sx)) = (ep, sx) {
                let ex_path = sx.path().to_path_buf();
                let sock_path = ep.socket_path();
                let init_ref = sx.write_frame(2, 2, [0.0; 2], 1.0, &[[0.25, 0.0, 0.0, 1.0]; 4]).ok();
                let req = OpenEditorRequest {
                    session_id: ep.session_id().to_string(),
                    ipc_addr: ep.ipc_addr().to_string(),
                    auth_token: ep.auth_token().to_string(),
                    exchange_path: ex_path.to_string_lossy().into_owned(),
                    param_id: "editor".into(),
                    time: 0.0,
                    title: "Mock Editor".into(),
                    state: mode.into(),
                    flat: vec![1.0],
                    texts: vec![mode.into()],
                    input: init_ref.map(effectcraft_effects::plugin::EditorImageRef::from),
                    layer_size: [2.0, 2.0],
                    comp_size: [2.0, 2.0],
                    fps: 30.0,
                };
                let open_res = p.open_editor(&req);
                // Main render pipe must remain immediately usable while the editor window session is active.
                let mut inv_px = vec![[0.25, 0.5, 1.0, 1.0]; 4];
                let inv_res = render("org.test.helper.invert", &mut inv_px, 2, 2, 1.0, false);
                let (mut saw_hello, mut saw_req, mut saw_preview, mut saw_final, mut saw_closed) = (false, false, false, false, false);
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while open_res.is_ok() && !saw_closed && std::time::Instant::now() < deadline {
                    if let Some(ev) = ep.try_recv() {
                        match ev {
                            EditorEvent::Connected => saw_hello = true,
                            EditorEvent::Message(EditorToHost::RequestFrame { time: Some(t), .. }) => {
                                saw_req = true;
                                if let Ok(img) = sx.write_frame(2, 2, [0.0; 2], 1.0, &[[t as f32, 0.0, 0.0, 1.0]; 4]) {
                                    ep.send(HostToEditor::FrameReady { time: t, image: img, layer_size: [2.0, 2.0], comp_size: [2.0, 2.0] });
                                }
                            }
                            EditorEvent::Message(EditorToHost::PreviewParams { set_params, .. }) => {
                                saw_preview = set_params.first().is_some_and(|u| u.id == "amount" && u.value == serde_json::json!(0.4));
                                ep.send(HostToEditor::Focus {});
                            }
                            EditorEvent::Message(EditorToHost::Commit { set_params }) if mode == "commit" => {
                                saw_final = set_params.first().is_some_and(|u| u.id == "amount" && u.value == serde_json::json!(0.9));
                            }
                            EditorEvent::Message(EditorToHost::Cancel {}) if mode == "cancel" => {
                                saw_final = true;
                            }
                            EditorEvent::Message(EditorToHost::Closed {}) => saw_closed = true,
                            EditorEvent::Disconnected(_) => break,
                            _ => {}
                        }
                    } else {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                drop(ep);
                drop(sx);
                let files_gone = !ex_path.exists() && sock_path.is_none_or(|sp| !sp.exists());
                ok = open_res.is_ok() && inv_res.is_ok() && saw_hello && saw_req && saw_preview && saw_final && saw_closed && files_gone;
                detail = format!(
                    "open={open_res:?} inv={inv_res:?} hello={saw_hello} req={saw_req} preview={saw_preview} final={saw_final} closed={saw_closed} files_gone={files_gone}"
                );
            } else {
                detail = "failed to create endpoint or exchange".into();
            }
        } else {
            detail = "external_editor effect missing".into();
        }
        all &= check(&format!("external editor session ({mode}) round-trips without blocking main pipe"), ok, detail);
    }

    // Effects that keep crashing it are turned off (and the list survives in the state dir).
    for _ in 0..3 {
        let _ = render("org.test.helper.crash", &mut vec![[0.0; 4]; 4], 2, 2, 1.0, false);
    }
    let r = render("org.test.helper.crash", &mut vec![[0.0; 4]; 4], 2, 2, 1.0, false);
    all &= check("repeat offenders are blocked", r.as_ref().is_err_and(|e| e.contains("turned off")), &r);
    all &= check("the block list is saved", std::fs::read_to_string(state.join("helper_blocklist.txt")).is_ok_and(|t| t.contains("org.test.helper.crash")), "");
    let r = effectcraft_helper_host::scan_paths(&[], true);
    all &= check("retry clears the block list", !effectcraft_helper_host::blocklist::is_blocked("org.test.helper.crash"), &r);

    // A hang is cut off by the timeout, also while EffectCraft is writing to a helper that
    // stopped reading.
    let t0 = std::time::Instant::now();
    let r = render("org.test.helper.hang", &mut vec![[0.0; 4]; 4], 2, 2, 1.0, false);
    all &= check(
        "a hanging helper times out",
        r.as_ref().is_err_and(|e| e.contains("did not answer")) && t0.elapsed() < Duration::from_secs(30),
        (&r, t0.elapsed()),
    );

    // The restarts above use up the helper's restarts for this minute, so it can't start again.
    // That is not the fault of the effect being rendered: it fails, but is not charged and never
    // turned off (it would be after CRASH_LIMIT charged failures).
    let starts: Vec<_> = (0..4).map(|_| render("org.test.helper.invert", &mut vec![[0.0; 4]; 4], 2, 2, 1.0, false)).collect();
    all &= check(
        "a helper that can't start doesn't block the effect",
        starts.iter().all(|r| r.as_ref().is_err_and(|e| e.contains("keeps stopping")))
            && !effectcraft_helper_host::blocklist::is_blocked("org.test.helper.invert"),
        &starts,
    );

    all &= video::run_checks(&exe);

    #[cfg(unix)]
    {
        let pidfile = std::env::temp_dir().join(format!("ec-grandchild-{}.pid", std::process::id()));
        let _ = std::fs::remove_file(&pidfile);
        let started = effectcraft_helper_host::client::Helper::start(&exe);
        let mut killed = false;
        let detail;
        if let Ok((helper, effects, _)) = started {
            if let Some(remote) = effects.into_iter().find(|e| e.manifest.id == "org.test.helper.spawn_grandchild") {
                let m = remote.manifest.clone();
                let fx = effectcraft_helper_host::client::HelperEffect::new(Arc::clone(&helper), remote);
                let mut px = vec![[0.0; 4]; 4];
                let mut f = PluginFrame { width: 2, height: 2, pixels: &mut px, scale: 1.0, origin: [0.0; 2], layer_size: [2.0; 2] };
                let texts = vec![pidfile.to_string_lossy().into_owned()];
                let params = PluginParams { manifest: &m, flat: &[1.0], texts: &texts };
                let r = fx.render_v2(&mut f, &params, 0.0, &TestHost::default());
                let pid_deadline = std::time::Instant::now() + Duration::from_secs(2);
                let mut pid_num: Option<i32> = None;
                while r.is_ok() && pid_num.is_none() && std::time::Instant::now() < pid_deadline {
                    pid_num = std::fs::read_to_string(&pidfile).ok().and_then(|s| s.trim().parse().ok());
                    if pid_num.is_none() {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
                if r.is_ok()
                    && let Some(raw) = pid_num
                    && let Some(pid) = rustix::process::Pid::from_raw(raw)
                {
                    let alive_before = rustix::process::test_kill_process(pid).is_ok();
                    helper.stop();
                    let deadline = std::time::Instant::now() + Duration::from_secs(2);
                    while rustix::process::test_kill_process(pid).is_ok() && std::time::Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    let alive_after = rustix::process::test_kill_process(pid).is_ok();
                    killed = alive_before && !alive_after;
                    detail = format!("pid={raw} alive_before={alive_before} alive_after={alive_after}");
                } else {
                    detail = format!("render={r:?} pid={pid_num:?}");
                    helper.stop();
                }
            } else {
                detail = "spawn_grandchild effect missing".into();
                helper.stop();
            }
        } else {
            detail = format!("helper start failed: {:?}", started.err());
        }
        let _ = std::fs::remove_file(&pidfile);
        all &= check("stopping helper terminates grandchild worker process group", killed, detail);
    }

    effectcraft_helper_host::stop_all();
    let _ = std::fs::remove_dir_all(&state);
    all
}

/// The one test this binary reports to test runners.
const TEST_NAME: &str = "helper_protocol";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--sleep-child") {
        if let Some(pidfile) = args.get(i + 1) {
            let _ = std::fs::write(pidfile, std::process::id().to_string());
        }
        std::thread::sleep(Duration::from_secs(60));
        return;
    }
    if args.iter().any(|a| a == HELPER_ARG) {
        if video::is_fake() {
            if let Err(e) = video::serve_fake() {
                eprintln!("fake video helper: {e}");
                std::process::exit(1);
            }
            return;
        }
        if let Err(e) = serve(&mut FakeProvider) {
            eprintln!("fake helper: {e}");
            std::process::exit(1);
        }
        return;
    }
    // The libtest listing protocol cargo-nextest uses (`--list --format terse`, with and without
    // `--ignored`): one `name: test` line, then nextest runs `<binary> helper_protocol --exact`.
    if args.iter().any(|a| a == "--list") {
        if !args.iter().any(|a| a == "--ignored") {
            println!("{TEST_NAME}: test");
        }
        return;
    }
    // Keep the hang check short.
    effectcraft_helper_host::client::set_render_timeout(Duration::from_secs(3));
    if !run_checks() {
        std::process::exit(1);
    }
}
