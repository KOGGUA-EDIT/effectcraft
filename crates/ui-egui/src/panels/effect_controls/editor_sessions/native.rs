use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};

use effectcraft_engine::effects::Buf;
use effectcraft_engine::effects::plugin::{EditorImageRef, EffectPlugin, OpenEditorRequest, UiParamUpdate, flatten_params, flatten_texts, plugin};
use effectcraft_engine::keyframe::Value;
use effectcraft_engine::project::{ItemId, LayerId, Node, Project, PropGroup};
use effectcraft_engine::render::{EvalCtx, ExprHost, FootageSource, LayerCache, RenderOpts, Renderer};
use effectcraft_engine::time::Tick;
use effectcraft_helper_host::editor_session::{EditorEndpoint, EditorEvent, EditorToHost, HostToEditor, SessionExchange};
use serde_json::json;

use super::super::custom_ui::{find_effect_group, find_prop_by_match_id};
use crate::EffectcraftApp;

const INITIAL_FRAME_MAX_DIM: u32 = 2048;

pub(crate) type SessionKey = (LayerId, u64, u64);

pub(crate) struct OpenTarget {
    pub layer_id: LayerId,
    pub effect_uid: u64,
    pub prop_uid: u64,
    pub title: String,
    pub effect_id: String,
    pub param_match_id: String,
}

#[derive(Clone)]
struct FrameSnapshot {
    project: Arc<Project>,
    footage: Arc<dyn FootageSource>,
    expr: Option<Arc<dyn ExprHost>>,
    layer_cache: Arc<LayerCache>,
    comp_id: ItemId,
    comp_time: Tick,
}

struct EvaluatedFrame {
    buf: Buf,
    layer_size: [f64; 2],
    comp_size: [f64; 2],
}

struct FrameRequestJob {
    snapshot: FrameSnapshot,
    layer_id: LayerId,
    effect_uid: u64,
    time: Option<f64>,
    max_dim: Option<u32>,
}

struct WorkerState {
    pending: Option<FrameRequestJob>,
    stop: bool,
}

/// Single-slot coalescing background worker for `request_frame` messages.
struct FrameWorker {
    state: Arc<(Mutex<WorkerState>, Condvar)>,
}

impl FrameWorker {
    fn start(endpoint: Arc<EditorEndpoint>, exchange: Arc<Mutex<SessionExchange>>) -> Self {
        let state = Arc::new((Mutex::new(WorkerState { pending: None, stop: false }), Condvar::new()));
        let state_bg = Arc::clone(&state);
        let _ = std::thread::Builder::new().name(format!("ec-ed-frame {}", endpoint.session_id())).spawn(move || {
            loop {
                let job = {
                    let (lock, cv) = &*state_bg;
                    let mut st = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    while st.pending.is_none() && !st.stop {
                        st = cv.wait(st).unwrap_or_else(PoisonError::into_inner);
                    }
                    if st.stop {
                        return;
                    }
                    st.pending.take()
                };
                let Some(job) = job else { continue };
                let result = eval_effect_input_frame(&job.snapshot, job.layer_id, job.effect_uid, job.time, job.max_dim);
                if state_bg.0.lock().unwrap_or_else(PoisonError::into_inner).stop {
                    return;
                }
                match result {
                    Ok((time, frame)) => {
                        let written = {
                            let mut ex = exchange.lock().unwrap_or_else(PoisonError::into_inner);
                            ex.write_frame(frame.buf.img.width, frame.buf.img.height, frame.buf.offset, frame.buf.scale, &frame.buf.img.data)
                        };
                        match written {
                            Ok(image) => {
                                endpoint.send(HostToEditor::FrameReady { time, image, layer_size: frame.layer_size, comp_size: frame.comp_size });
                            }
                            Err(message) => {
                                endpoint.send(HostToEditor::FrameError { message });
                            }
                        }
                    }
                    Err(message) => {
                        endpoint.send(HostToEditor::FrameError { message });
                    }
                }
            }
        });
        Self { state }
    }

    fn submit(&self, job: FrameRequestJob) {
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if !st.stop {
            st.pending = Some(job);
            cv.notify_one();
        }
    }

    fn stop(&self) {
        let (lock, cv) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(PoisonError::into_inner);
        st.pending = None;
        st.stop = true;
        cv.notify_all();
    }
}

impl Drop for FrameWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

struct EditorSession {
    comp_id: ItemId,
    layer_id: LayerId,
    effect_uid: u64,
    prop_uid: u64,
    effect_id: String,
    param_match_id: String,
    project_epoch: u64,
    endpoint: Arc<EditorEndpoint>,
    exchange: Arc<Mutex<SessionExchange>>,
    launch_rx: Option<Receiver<Result<(), String>>>,
    frame_worker: FrameWorker,
    before_group: PropGroup,
    base_merge_key: String,
    last_merge_key: Option<String>,
    preview_modified: bool,
    undo_depth_at_first_preview: Option<usize>,
    last_synced_hash: u64,
    last_checked_revision: u64,
    last_checked_time: Tick,
}

impl EditorSession {
    fn close(&self) {
        self.frame_worker.stop();
        self.endpoint.close();
        self.exchange.lock().unwrap_or_else(PoisonError::into_inner).cleanup();
    }
}

impl Drop for EditorSession {
    fn drop(&mut self) {
        self.close();
    }
}

/// Manages all active standalone external editor sessions for one [`EffectcraftApp`].
#[derive(Default)]
pub(crate) struct EditorSessions {
    sessions: HashMap<SessionKey, EditorSession>,
    closers: Arc<Mutex<Vec<Weak<EditorEndpoint>>>>,
}

impl EditorSessions {
    pub(crate) fn is_open(&self, layer_id: LayerId, effect_uid: u64, prop_uid: u64) -> bool {
        self.sessions.contains_key(&(layer_id, effect_uid, prop_uid))
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.sessions.values().any(|s| s.endpoint.has_pending())
    }

    /// Send `close {}` to every active editor without requiring `&mut self` (used from `begin_exit`).
    pub(crate) fn close_all_shared(&self) {
        let mut list = self.closers.lock().unwrap_or_else(PoisonError::into_inner);
        list.retain(|w| {
            if let Some(ep) = w.upgrade() {
                ep.close();
                true
            } else {
                false
            }
        });
    }

    pub(crate) fn close_all(&mut self) {
        for (_, sess) in self.sessions.drain() {
            sess.close();
        }
        self.close_all_shared();
    }
}

impl Drop for EditorSessions {
    fn drop(&mut self) {
        self.close_all();
    }
}

/// Whether external standalone editors are allowed (disabled by fallback env vars).
pub(crate) fn external_editors_enabled() -> bool {
    if std::env::var_os("EFFECTCRAFT_POPOUT_EMBEDDED").is_some() {
        return false;
    }
    !matches!(std::env::var("EFFECTCRAFT_EXTERNAL_EDITOR").as_deref(), Ok("0" | "false" | "off"))
}

pub(crate) fn should_use_external_editor(param_external: bool, pl: &dyn EffectPlugin, param_id: &str) -> bool {
    external_editors_enabled() && (param_external || pl.supports_external_editor(param_id))
}

fn eval_effect_input_frame(
    snapshot: &FrameSnapshot,
    layer_id: LayerId,
    effect_uid: u64,
    req_time: Option<f64>,
    max_dim: Option<u32>,
) -> Result<(f64, EvaluatedFrame), String> {
    let comp = snapshot.project.comp(snapshot.comp_id).ok_or_else(|| "composition no longer exists".to_string())?;
    let layer = comp.layer(layer_id).ok_or_else(|| "layer no longer exists".to_string())?;
    let fx_group = layer.effects().ok_or_else(|| "layer has no effects".to_string())?;
    let effect_index = fx_group.groups().position(|g| g.uid == effect_uid).ok_or_else(|| "effect no longer exists".to_string())?;
    let (comp_time, layer_time) = match req_time {
        Some(t) if t.is_finite() => {
            let lt = Tick::from_seconds_f64(t.clamp(-1e6, 1e6));
            (layer.comp_time(lt), t)
        }
        Some(_) => return Err("frame request time must be finite".into()),
        None => (snapshot.comp_time, layer.layer_time(snapshot.comp_time).seconds()),
    };
    let ectx = EvalCtx {
        project: &snapshot.project,
        comp_id: snapshot.comp_id,
        comp,
        time: comp_time,
        expr: snapshot.expr.as_deref(),
        footage: None,
        property_overrides: &[],
        media_overrides: &[],
        reads: None,
    };
    let (layer_size, _) = ectx.effect_bounds(layer);
    let comp_size = [f64::from(comp.width), f64::from(comp.height)];
    let limit = max_dim.filter(|&d| d > 0).map(|d| d.clamp(1, 16_384));
    let base_max = if layer.switches.adjustment { comp_size[0].max(comp_size[1]) } else { layer_size[0].max(layer_size[1]) };
    let render_scale = match limit {
        Some(lim) if base_max > f64::from(lim) && base_max.is_finite() => (f64::from(lim) / base_max).clamp(1.0 / 64.0, 1.0),
        _ => 1.0,
    };
    let mut r = Renderer::new(&snapshot.project, &*snapshot.footage, RenderOpts { scale: render_scale, ..Default::default() });
    r.expr = snapshot.expr.as_deref();
    r.cache = Some(&snapshot.layer_cache);
    let mut buf = r.effect_input(&ectx, layer, effect_index).ok_or_else(|| "this layer has no pixels at the requested time".to_string())?;
    if buf.img.width == 0 || buf.img.height == 0 {
        return Err("effect input frame is empty".into());
    }
    if let Some(lim) = limit {
        let cur_max = buf.img.width.max(buf.img.height);
        if cur_max > lim {
            let (old_w, old_h) = (buf.img.width, buf.img.height);
            let ratio = f64::from(lim) / f64::from(cur_max);
            let new_w = ((f64::from(old_w) * ratio).round() as u32).clamp(1, lim);
            let new_h = ((f64::from(old_h) * ratio).round() as u32).clamp(1, lim);
            let fx = f64::from(new_w) / f64::from(old_w);
            let fy = f64::from(new_h) / f64::from(old_h);
            buf.img = effectcraft_engine::raster::resample(&buf.img, new_w, new_h);
            buf.offset[0] *= fx;
            buf.offset[1] *= fy;
            buf.scale *= if old_w >= old_h { fx } else { fy };
        }
    }
    Ok((layer_time, EvaluatedFrame { buf, layer_size, comp_size }))
}

struct ParamState {
    layer_time: f64,
    state: String,
    flat: Vec<f64>,
    texts: Vec<String>,
    layer_size: [f64; 2],
    comp_size: [f64; 2],
    fps: f64,
    fx_group: PropGroup,
}

fn eval_param_state(
    project: &Project,
    expr: Option<&dyn ExprHost>,
    comp_id: ItemId,
    comp_time: Tick,
    target: (LayerId, u64, &str, &str),
) -> Option<ParamState> {
    let (layer_id, effect_uid, effect_id, param_match_id) = target;
    let comp = project.comp(comp_id)?;
    let layer = comp.layer(layer_id)?;
    let fx_group = find_effect_group(layer, effect_uid)?;
    let prop = find_prop_by_match_id(fx_group, param_match_id)?;
    let pl = plugin(effect_id)?;
    let m = pl.manifest();
    let ectx = EvalCtx { project, comp_id, comp, time: comp_time, expr, footage: None, property_overrides: &[], media_overrides: &[], reads: None };
    let params_map = effectcraft_engine::effects::flatten_params(fx_group, &mut |pr| ectx.value(layer, pr));
    let layer_size = ectx.effect_bounds(layer).0;
    let comp_size = [f64::from(comp.width), f64::from(comp.height)];
    let flat = flatten_params(m, &params_map, [0.0, 0.0], 1.0, layer_size);
    let texts = flatten_texts(m, &params_map);
    let state = match ectx.value(layer, prop) {
        Value::Str(s) => s,
        _ => String::new(),
    };
    let layer_time = layer.layer_time(comp_time).seconds();
    let fps = comp.frame_rate.as_f64();
    Some(ParamState { layer_time, state, flat, texts, layer_size, comp_size, fps, fx_group: fx_group.clone() })
}

fn hash_param_state(ps: &ParamState) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    ps.layer_time.to_bits().hash(&mut h);
    ps.state.hash(&mut h);
    for &v in &ps.flat {
        v.to_bits().hash(&mut h);
    }
    for s in &ps.texts {
        s.hash(&mut h);
    }
    h.finish()
}

fn make_snapshot(app: &EffectcraftApp, comp_id: ItemId, comp_time: Tick) -> FrameSnapshot {
    FrameSnapshot {
        project: app.session.project.clone(),
        footage: app.session.footage.clone(),
        expr: app.session.expr.clone(),
        layer_cache: app.session.layer_cache.clone(),
        comp_id,
        comp_time,
    }
}

/// Open a standalone external editor for `target`, or send `focus {}` if already open.
pub(crate) fn open_or_focus(app: &mut EffectcraftApp, ctx: &egui::Context, target: &OpenTarget) {
    let key = (target.layer_id, target.effect_uid, target.prop_uid);
    if let Some(existing) = app.editor_sessions.sessions.get(&key) {
        existing.endpoint.send(HostToEditor::Focus {});
        ctx.request_repaint();
        return;
    }
    let Some(comp_id) = app.session.active_comp_id() else { return };
    let comp_time = app.session.time();
    let Some(pl) = plugin(&target.effect_id) else {
        app.ui.status = format!("plug-in `{}` is not registered", target.effect_id);
        return;
    };
    let Some(ps) = eval_param_state(
        &app.session.project,
        app.session.expr.as_deref(),
        comp_id,
        comp_time,
        (target.layer_id, target.effect_uid, &target.effect_id, &target.param_match_id),
    ) else {
        app.ui.status = "target effect parameter no longer exists".into();
        return;
    };
    let exchange = match SessionExchange::create() {
        Ok(ex) => Arc::new(Mutex::new(ex)),
        Err(e) => {
            app.ui.status = format!("can't create editor exchange file: {e}");
            return;
        }
    };
    let wake_ctx = ctx.clone();
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || wake_ctx.request_repaint());
    let endpoint = match EditorEndpoint::create(Arc::clone(&wake)) {
        Ok(ep) => Arc::new(ep),
        Err(e) => {
            app.ui.status = format!("can't create editor IPC endpoint: {e}");
            return;
        }
    };
    {
        let mut closers = app.editor_sessions.closers.lock().unwrap_or_else(PoisonError::into_inner);
        closers.retain(|w| w.strong_count() > 0);
        closers.push(Arc::downgrade(&endpoint));
    }

    let session_id = endpoint.session_id().to_string();
    let base_merge_key = format!("ext-editor-{session_id}");
    let last_synced_hash = hash_param_state(&ps);
    let exchange_path = exchange.lock().unwrap_or_else(PoisonError::into_inner).path().to_string_lossy().into_owned();
    let (launch_tx, launch_rx) = channel();
    let snapshot = make_snapshot(app, comp_id, comp_time);
    let exchange_bg = Arc::clone(&exchange);
    let ipc_addr = endpoint.ipc_addr().to_string();
    let auth_token = endpoint.auth_token().to_string();
    let title = target.title.clone();
    let param_id = target.param_match_id.clone();
    let layer_id = target.layer_id;
    let effect_uid = target.effect_uid;
    let init_state = ps.state.clone();
    let init_flat = ps.flat.clone();
    let init_texts = ps.texts.clone();
    let init_layer_time = ps.layer_time;
    let init_layer_size = ps.layer_size;
    let init_comp_size = ps.comp_size;
    let init_fps = ps.fps;

    let frame_worker = FrameWorker::start(Arc::clone(&endpoint), Arc::clone(&exchange));
    let spawned = std::thread::Builder::new().name(format!("ec-editor-launch {session_id}")).spawn({
        let session_id = session_id.clone();
        move || {
            let input =
                eval_effect_input_frame(&snapshot, layer_id, effect_uid, None, Some(INITIAL_FRAME_MAX_DIM)).ok().and_then(|(_, frame)| {
                    let mut ex = exchange_bg.lock().unwrap_or_else(PoisonError::into_inner);
                    ex.write_frame(frame.buf.img.width, frame.buf.img.height, frame.buf.offset, frame.buf.scale, &frame.buf.img.data)
                        .ok()
                        .map(|r| EditorImageRef { offset: r.offset, width: r.width, height: r.height, origin: r.origin, scale: r.scale })
                });
            let req = OpenEditorRequest {
                session_id,
                ipc_addr,
                auth_token,
                exchange_path,
                param_id,
                time: init_layer_time,
                title,
                state: init_state,
                flat: init_flat,
                texts: init_texts,
                input,
                layer_size: init_layer_size,
                comp_size: init_comp_size,
                fps: init_fps,
            };
            let _ = launch_tx.send(pl.open_editor(&req));
            wake();
        }
    });
    if let Err(e) = spawned {
        frame_worker.stop();
        endpoint.close();
        app.ui.status = format!("can't spawn editor launcher: {e}");
        return;
    }

    app.editor_sessions.sessions.insert(
        key,
        EditorSession {
            comp_id,
            layer_id: target.layer_id,
            effect_uid: target.effect_uid,
            prop_uid: target.prop_uid,
            effect_id: target.effect_id.clone(),
            param_match_id: target.param_match_id.clone(),
            project_epoch: app.session.script_ui.project_epoch,
            endpoint,
            exchange,
            launch_rx: Some(launch_rx),
            frame_worker,
            before_group: ps.fx_group,
            base_merge_key,
            last_merge_key: None,
            preview_modified: false,
            undo_depth_at_first_preview: None,
            last_synced_hash,
            last_checked_revision: app.session.revision,
            last_checked_time: comp_time,
        },
    );
    ctx.request_repaint();
}

/// Close and clean up a single external editor session if open.
pub(crate) fn close_session(app: &mut EffectcraftApp, layer_id: LayerId, effect_uid: u64, prop_uid: u64) {
    if let Some(sess) = app.editor_sessions.sessions.remove(&(layer_id, effect_uid, prop_uid)) {
        if app.session.history.merge_key.as_deref() == sess.last_merge_key.as_deref() {
            app.session.history.merge_key = None;
        }
        sess.close();
    }
}

fn target_exists(project: &Project, sess: &EditorSession) -> bool {
    project
        .comp(sess.comp_id)
        .and_then(|c| c.layer(sess.layer_id))
        .and_then(|l| find_effect_group(l, sess.effect_uid))
        .is_some_and(|fx| fx.find(sess.prop_uid).is_some())
}

fn apply_param_updates(app: &mut EffectcraftApp, ctx: &egui::Context, sess: &EditorSession, updates: &[UiParamUpdate], merge_key: &str) -> bool {
    if updates.is_empty() {
        return false;
    }
    let Some(fx_group) =
        app.session.project.comp(sess.comp_id).and_then(|c| c.layer(sess.layer_id)).and_then(|l| find_effect_group(l, sess.effect_uid)).cloned()
    else {
        return false;
    };
    let rev_before = app.session.revision;
    for upd in updates {
        let target = fx_group.prop(&upd.id).or_else(|| find_prop_by_match_id(&fx_group, &upd.id));
        let Some(prop) = target else {
            log::warn!("external editor `{}`: unknown parameter `{}`", sess.effect_id, upd.id);
            continue;
        };
        let params = json!({
            "comp": sess.comp_id.0,
            "layer": sess.layer_id.0,
            "prop": prop.uid,
            "value": upd.value,
            "merge": merge_key,
        });
        if let Err(e) = crate::menus::invoke(app, ctx, "prop.set", params) {
            app.ui.status = e;
        }
    }
    app.session.revision != rev_before
}

fn rollback_preview(app: &mut EffectcraftApp, sess: &EditorSession) {
    if !sess.preview_modified {
        return;
    }
    let exact_merge = sess.last_merge_key.is_some()
        && app.session.history.merge_key.as_deref() == sess.last_merge_key.as_deref()
        && Some(app.session.history.undo.len()) == sess.undo_depth_at_first_preview;
    if exact_merge {
        if app.session.undo() {
            let _ = app.session.history.redo.pop();
        }
        return;
    }
    let before_group = sess.before_group.clone();
    let (comp_id, layer_id, effect_uid) = (sess.comp_id, sess.layer_id, sess.effect_uid);
    let _ = app.session.edit("Cancel External Editor", None, |proj, _| {
        let Some(comp) = proj.comp_mut(comp_id) else { return Ok(()) };
        let Some(layer) = comp.layer_mut(layer_id) else { return Ok(()) };
        let Some(fx_root) = layer.props.sub_mut("effects") else { return Ok(()) };
        if let Some(slot) = fx_root.children.iter_mut().find(|n| matches!(n, Node::Group(g) if g.uid == effect_uid)) {
            *slot = Node::Group(before_group);
        }
        Ok(())
    });
    app.session.history.merge_key = None;
}

fn refresh_synced_hash(app: &EffectcraftApp, sess: &mut EditorSession) {
    let comp_time = app.session.time_of(sess.comp_id);
    if let Some(ps) = eval_param_state(
        &app.session.project,
        app.session.expr.as_deref(),
        sess.comp_id,
        comp_time,
        (sess.layer_id, sess.effect_uid, &sess.effect_id, &sess.param_match_id),
    ) {
        sess.last_synced_hash = hash_param_state(&ps);
    }
    sess.last_checked_revision = app.session.revision;
    sess.last_checked_time = comp_time;
}

fn maybe_push_params_changed(app: &EffectcraftApp, sess: &mut EditorSession, force: bool) {
    if !sess.endpoint.is_connected() {
        return;
    }
    let comp_time = app.session.time_of(sess.comp_id);
    if !force && app.session.revision == sess.last_checked_revision && comp_time == sess.last_checked_time {
        return;
    }
    sess.last_checked_revision = app.session.revision;
    sess.last_checked_time = comp_time;
    let Some(ps) = eval_param_state(
        &app.session.project,
        app.session.expr.as_deref(),
        sess.comp_id,
        comp_time,
        (sess.layer_id, sess.effect_uid, &sess.effect_id, &sess.param_match_id),
    ) else {
        return;
    };
    let h = hash_param_state(&ps);
    if h != sess.last_synced_hash {
        sess.last_synced_hash = h;
        sess.endpoint.send(HostToEditor::ParamsChanged { time: ps.layer_time, state: ps.state, flat: ps.flat, texts: ps.texts });
    }
}

fn handle_event(app: &mut EffectcraftApp, ctx: &egui::Context, sess: &mut EditorSession, ev: EditorEvent) -> (bool, bool) {
    // Returns (keep_session, changed).
    match ev {
        EditorEvent::Connected => {
            maybe_push_params_changed(app, sess, true);
            (true, false)
        }
        EditorEvent::Message(EditorToHost::RequestFrame { time, max_dim }) => {
            let comp_time = app.session.time_of(sess.comp_id);
            let snapshot = make_snapshot(app, sess.comp_id, comp_time);
            sess.frame_worker.submit(FrameRequestJob { snapshot, layer_id: sess.layer_id, effect_uid: sess.effect_uid, time, max_dim });
            (true, false)
        }
        EditorEvent::Message(EditorToHost::PreviewParams { set_params, merge_key }) => {
            let eff_merge = match merge_key.as_deref().filter(|s| !s.is_empty()) {
                Some(mk) => format!("{}:{mk}", sess.base_merge_key),
                None => sess.base_merge_key.clone(),
            };
            let mutated = apply_param_updates(app, ctx, sess, &set_params, &eff_merge);
            if mutated && !sess.preview_modified {
                sess.preview_modified = true;
                sess.undo_depth_at_first_preview = Some(app.session.history.undo.len());
            }
            if mutated {
                sess.last_merge_key = Some(eff_merge);
            }
            refresh_synced_hash(app, sess);
            (true, mutated)
        }
        EditorEvent::Message(EditorToHost::Commit { set_params }) => {
            let eff_merge = sess.last_merge_key.clone().unwrap_or_else(|| sess.base_merge_key.clone());
            let mutated = apply_param_updates(app, ctx, sess, &set_params, &eff_merge);
            app.session.history.merge_key = None;
            if let Some(fx_group) =
                app.session.project.comp(sess.comp_id).and_then(|c| c.layer(sess.layer_id)).and_then(|l| find_effect_group(l, sess.effect_uid)).cloned()
            {
                sess.before_group = fx_group;
            }
            sess.preview_modified = false;
            sess.undo_depth_at_first_preview = None;
            sess.last_merge_key = None;
            refresh_synced_hash(app, sess);
            (true, mutated)
        }
        EditorEvent::Message(EditorToHost::Cancel {}) => {
            rollback_preview(app, sess);
            sess.close();
            (false, true)
        }
        EditorEvent::Message(EditorToHost::Closed {}) | EditorEvent::Disconnected(_) => {
            if sess.last_merge_key.is_some() && app.session.history.merge_key.as_deref() == sess.last_merge_key.as_deref() {
                app.session.history.merge_key = None;
            }
            sess.close();
            (false, false)
        }
        EditorEvent::Message(EditorToHost::Hello { .. }) => (true, false),
    }
}

/// Non-blockingly poll all active external editor sessions once per frame.
pub(crate) fn poll_editor_sessions(app: &mut EffectcraftApp, ctx: &egui::Context) {
    if app.editor_sessions.sessions.is_empty() {
        return;
    }
    let current_epoch = app.session.script_ui.project_epoch;
    let active = std::mem::take(&mut app.editor_sessions.sessions);
    let mut keep = HashMap::with_capacity(active.len());
    let mut any_changed = false;

    for (key, mut sess) in active {
        if sess.project_epoch != current_epoch || !target_exists(&app.session.project, &sess) {
            sess.close();
            any_changed = true;
            continue;
        }
        if let Some(rx) = sess.launch_rx.take() {
            match rx.try_recv() {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    app.ui.status = e;
                    sess.close();
                    any_changed = true;
                    continue;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => sess.launch_rx = Some(rx),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
            }
        }
        let mut alive = true;
        while let Some(ev) = sess.endpoint.try_recv() {
            let (stay, changed) = handle_event(app, ctx, &mut sess, ev);
            any_changed |= changed;
            if !stay {
                alive = false;
                break;
            }
        }
        if alive {
            maybe_push_params_changed(app, &mut sess, false);
            keep.insert(key, sess);
        }
    }

    app.editor_sessions.sessions = keep;
    if any_changed {
        ctx.request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use effectcraft_engine::effects::plugin::{PluginFrame, PluginManifest, PluginParam, PluginParamKind, PluginParams, register_plugin};
    use effectcraft_engine::project::LayerSource;
    use effectcraft_helper_host::editor_session::EditorClient;
    use effectcraft_helper_host::frames::Exchange;
    use effectcraft_helper_host::protocol::ImageRef;

    use super::*;

    struct MockExtPlugin {
        manifest: PluginManifest,
        launched: Arc<Mutex<Vec<OpenEditorRequest>>>,
    }

    impl EffectPlugin for MockExtPlugin {
        fn manifest(&self) -> &PluginManifest {
            &self.manifest
        }

        fn render(&self, _frame: &mut PluginFrame, _params: &PluginParams, _time: f64) -> Result<(), String> {
            Ok(())
        }

        fn open_editor(&self, req: &OpenEditorRequest) -> Result<(), String> {
            self.launched.lock().unwrap_or_else(PoisonError::into_inner).push(req.clone());
            Ok(())
        }
    }

    fn unique_id(prefix: &str) -> String {
        static N: AtomicUsize = AtomicUsize::new(0);
        format!("{prefix}.{}", N.fetch_add(1, Ordering::Relaxed))
    }

    fn setup_app(effect_id: &str, adjustment: bool) -> (EffectcraftApp, egui::Context, OpenTarget, PathBuf, Arc<Mutex<Vec<OpenEditorRequest>>>) {
        let launched = Arc::new(Mutex::new(Vec::new()));
        let manifest = PluginManifest {
            api: 2,
            id: effect_id.into(),
            name: "Mock Looks".into(),
            category: "Test".into(),
            version: "1".into(),
            author: String::new(),
            description: String::new(),
            overlay: false,
            margin: 0,
            cache: Default::default(),
            params: vec![
                PluginParam {
                    id: "amount".into(),
                    name: "Amount".into(),
                    group: String::new(),
                    kind: PluginParamKind::Slider { default: 0.25, min: 0.0, max: 1.0, slider_min: None, slider_max: None, decimals: 2, integer: false },
                },
                PluginParam {
                    id: "editor".into(),
                    name: "Editor".into(),
                    group: String::new(),
                    kind: PluginParamKind::CustomUi {
                        default: "{}".into(),
                        height: 80.0,
                        expanded: false,
                        popout: true,
                        popout_size: None,
                        external_editor: true,
                    },
                },
            ],
        };
        register_plugin(Arc::new(MockExtPlugin { manifest, launched: Arc::clone(&launched) })).unwrap();

        let mut app = EffectcraftApp::new(effectcraft_engine::Session::new());
        let comp_res = app.session.execute("comp.new", json!({"name": "Main", "width": 64, "height": 64, "fps": 24, "duration": 2.0})).unwrap();
        let _comp_id = comp_res["comp"].as_u64().unwrap();
        let bg_res = app.session.execute("layer.newSolid", json!({"name": "BG", "width": 64, "height": 64, "color": [1.0, 0.0, 0.0]})).unwrap();
        let bg_id = bg_res["layer"].as_u64().unwrap();
        let target_layer_id = if adjustment {
            let adj_res = app.session.execute("layer.newAdjustment", json!({"name": "Adj"})).unwrap();
            adj_res["layer"].as_u64().unwrap()
        } else {
            bg_id
        };
        app.session.execute("effect.apply", json!({"layer": target_layer_id, "effect": effect_id})).unwrap();
        let comp = app.session.active_comp().unwrap();
        let layer = comp.layer(LayerId(target_layer_id)).unwrap();
        let fx_group = layer.effects().unwrap().groups().last().unwrap();
        let prop = fx_group.find_prop_or_group_prop("editor");
        let target = OpenTarget {
            layer_id: LayerId(target_layer_id),
            effect_uid: fx_group.uid,
            prop_uid: prop,
            title: "Mock Looks — Editor".into(),
            effect_id: effect_id.into(),
            param_match_id: "editor".into(),
        };
        let _ = LayerSource::Null;
        let ctx = egui::Context::default();
        (app, ctx, target, PathBuf::new(), launched)
    }

    trait FindPropHelper {
        fn find_prop_or_group_prop(&self, id: &str) -> u64;
    }

    impl FindPropHelper for PropGroup {
        fn find_prop_or_group_prop(&self, id: &str) -> u64 {
            find_prop_by_match_id(self, id).unwrap().uid
        }
    }

    fn wait_launch(app: &mut EffectcraftApp, ctx: &egui::Context, launched: &Arc<Mutex<Vec<OpenEditorRequest>>>) -> OpenEditorRequest {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            poll_editor_sessions(app, ctx);
            if let Some(req) = launched.lock().unwrap_or_else(PoisonError::into_inner).first().cloned() {
                return req;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for mock open_editor launch");
    }

    fn wait_host_msg(client: &mut EditorClient, app: &mut EffectcraftApp, ctx: &egui::Context) -> HostToEditor {
        client.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            poll_editor_sessions(app, ctx);
            match client.recv() {
                Ok(Some(msg)) => return msg,
                Ok(None) => panic!("host closed editor IPC unexpectedly"),
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        panic!("timed out waiting for HostToEditor message");
    }

    fn read_amount(app: &EffectcraftApp, target: &OpenTarget) -> f64 {
        let layer = app.session.active_comp().unwrap().layer(target.layer_id).unwrap();
        let fx = find_effect_group(layer, target.effect_uid).unwrap();
        match &find_prop_by_match_id(fx, "amount").unwrap().value {
            Value::Scalar(v) => *v,
            other => panic!("unexpected amount value: {other:?}"),
        }
    }

    #[test]
    fn external_editor_full_commit_and_cancel_lifecycle() {
        let effect_id = unique_id("org.test.ext_editor.commit");
        let (mut app, ctx, target, _, launched) = setup_app(&effect_id, false);
        let initial_undo = app.session.history.undo.len();

        open_or_focus(&mut app, &ctx, &target);
        let req = wait_launch(&mut app, &ctx, &launched);
        let ex_path = PathBuf::from(&req.exchange_path);
        assert!(ex_path.exists());
        let sock_path = app.editor_sessions.sessions.get(&(target.layer_id, target.effect_uid, target.prop_uid)).unwrap().endpoint.socket_path();

        // Check initial frame pixels directly from Exchange (red solid layer).
        let init_ref = req.input.expect("initial input frame");
        let mut ex = Exchange::open(&ex_path).unwrap();
        let init_px = ex.read(&ImageRef::from(init_ref)).unwrap();
        assert!(init_px[0][0] > 0.9 && init_px[0][1] < 0.1 && init_px[0][3] > 0.9, "px={:?}", init_px[0]);

        let mut client = EditorClient::connect(&req.ipc_addr).unwrap();
        client.hello(&req.session_id, &req.auth_token).unwrap();

        // Wait for connection to register, then duplicate open should send `focus {}` without a second launch.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            poll_editor_sessions(&mut app, &ctx);
            if app.editor_sessions.sessions.get(&(target.layer_id, target.effect_uid, target.prop_uid)).unwrap().endpoint.is_connected() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        open_or_focus(&mut app, &ctx, &target);
        assert_eq!(launched.lock().unwrap().len(), 1, "duplicate open must not launch twice");
        assert_eq!(wait_host_msg(&mut client, &mut app, &ctx), HostToEditor::Focus {});

        // Request a downscaled frame via `max_dim`.
        client.send(&EditorToHost::RequestFrame { time: Some(0.5), max_dim: Some(32) }).unwrap();
        let frame_msg = wait_host_msg(&mut client, &mut app, &ctx);
        let HostToEditor::FrameReady { image, .. } = frame_msg else {
            panic!("expected FrameReady, got {frame_msg:?}");
        };
        assert_eq!(image.width, 32);
        assert_eq!(image.height, 32);
        assert!((image.scale - 0.5).abs() < 1e-6);
        let scaled_px = ex.read(&image).unwrap();
        assert!(scaled_px[0][0] > 0.9 && scaled_px[0][1] < 0.1);

        // Two preview updates fold into ONE undo step and do not echo `params_changed`.
        client.send(&EditorToHost::PreviewParams { set_params: vec![UiParamUpdate { id: "amount".into(), value: json!(0.6) }], merge_key: None }).unwrap();
        client.send(&EditorToHost::PreviewParams { set_params: vec![UiParamUpdate { id: "amount".into(), value: json!(0.8) }], merge_key: None }).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && (read_amount(&app, &target) - 0.8).abs() > 1e-6 {
            poll_editor_sessions(&mut app, &ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!((read_amount(&app, &target) - 0.8).abs() < 1e-6);
        assert_eq!(app.session.history.undo.len(), initial_undo + 1);
        client.set_read_timeout(Some(Duration::from_millis(120))).unwrap();
        assert!(client.recv().is_err(), "editor's own preview must not echo params_changed");

        // Host-side change pushes `params_changed`.
        app.session.execute("prop.set", json!({"layer": target.layer_id.0, "path": format!("effects/#1/amount"), "value": 0.4})).unwrap();
        let sync_msg = wait_host_msg(&mut client, &mut app, &ctx);
        assert!(matches!(sync_msg, HostToEditor::ParamsChanged { ref flat, .. } if (flat[0] - 0.4).abs() < 1e-6), "got {sync_msg:?}");

        // Commit folds final update and clears merge key.
        client.send(&EditorToHost::Commit { set_params: vec![UiParamUpdate { id: "amount".into(), value: json!(0.9) }] }).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && (read_amount(&app, &target) - 0.9).abs() > 1e-6 {
            poll_editor_sessions(&mut app, &ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!((read_amount(&app, &target) - 0.9).abs() < 1e-6);
        assert!(app.session.history.merge_key.is_none());
        assert!(app.session.undo());
        assert!((read_amount(&app, &target) - 0.4).abs() < 1e-6, "single undo after commit should restore pre-commit value");
        assert!(app.session.redo());
        assert!((read_amount(&app, &target) - 0.9).abs() < 1e-6);

        // Close cleanly removes socket and exchange files.
        client.send(&EditorToHost::Closed {}).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && app.editor_sessions.is_open(target.layer_id, target.effect_uid, target.prop_uid) {
            poll_editor_sessions(&mut app, &ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!app.editor_sessions.is_open(target.layer_id, target.effect_uid, target.prop_uid));
        drop(ex);
        drop(client);
        assert!(!ex_path.exists());
        if let Some(sp) = sock_path {
            assert!(!sp.exists());
        }
    }

    #[test]
    fn external_editor_cancel_rolls_back_and_adjustment_input_renders_below() {
        let effect_id = unique_id("org.test.ext_editor.cancel");
        let (mut app, ctx, target, _, launched) = setup_app(&effect_id, true);
        let initial_undo = app.session.history.undo.len();

        open_or_focus(&mut app, &ctx, &target);
        let req = wait_launch(&mut app, &ctx, &launched);
        let ex_path = PathBuf::from(&req.exchange_path);
        let mut ex = Exchange::open(&ex_path).unwrap();
        let init_px = ex.read(&ImageRef::from(req.input.expect("adjustment input frame"))).unwrap();
        assert!(init_px[0][0] > 0.9 && init_px[0][1] < 0.1, "adjustment layer must see red layer below, got {:?}", init_px[0]);

        let mut client = EditorClient::connect(&req.ipc_addr).unwrap();
        client.hello(&req.session_id, &req.auth_token).unwrap();
        client.send(&EditorToHost::PreviewParams { set_params: vec![UiParamUpdate { id: "amount".into(), value: json!(0.75) }], merge_key: None }).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && (read_amount(&app, &target) - 0.75).abs() > 1e-6 {
            poll_editor_sessions(&mut app, &ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!((read_amount(&app, &target) - 0.75).abs() < 1e-6);

        client.send(&EditorToHost::Cancel {}).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && app.editor_sessions.is_open(target.layer_id, target.effect_uid, target.prop_uid) {
            poll_editor_sessions(&mut app, &ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!((read_amount(&app, &target) - 0.25).abs() < 1e-6, "cancel must restore pre-open value");
        assert_eq!(app.session.history.undo.len(), initial_undo, "cancel must leave no stray undo step");
        assert!(app.session.history.redo.is_empty());
        drop(ex);
        drop(client);
        assert!(!ex_path.exists());
    }

    #[test]
    fn external_editor_disconnect_and_project_epoch_cleanup() {
        let effect_id = unique_id("org.test.ext_editor.cleanup");
        let (mut app, ctx, target, _, launched) = setup_app(&effect_id, false);

        // 1. Sudden disconnect cleans up without touching project data.
        open_or_focus(&mut app, &ctx, &target);
        let req = wait_launch(&mut app, &ctx, &launched);
        let ex_path = PathBuf::from(&req.exchange_path);
        let client = EditorClient::connect(&req.ipc_addr).unwrap();
        drop(client);
        let mut client = EditorClient::connect(&req.ipc_addr).unwrap();
        client.hello(&req.session_id, &req.auth_token).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            poll_editor_sessions(&mut app, &ctx);
            if app.editor_sessions.sessions.get(&(target.layer_id, target.effect_uid, target.prop_uid)).is_some_and(|s| s.endpoint.is_connected()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(client);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && app.editor_sessions.is_open(target.layer_id, target.effect_uid, target.prop_uid) {
            poll_editor_sessions(&mut app, &ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!app.editor_sessions.is_open(target.layer_id, target.effect_uid, target.prop_uid));
        assert!(!ex_path.exists());

        // 2. Project switch (epoch change) sends `close {}` and cleans up files.
        open_or_focus(&mut app, &ctx, &target);
        let deadline = Instant::now() + Duration::from_secs(5);
        let req2 = loop {
            poll_editor_sessions(&mut app, &ctx);
            let list = launched.lock().unwrap();
            if list.len() >= 2 {
                break list[1].clone();
            }
            drop(list);
            assert!(Instant::now() < deadline, "timed out waiting for second launch");
            std::thread::sleep(Duration::from_millis(10));
        };
        let ex_path2 = PathBuf::from(&req2.exchange_path);
        let mut client2 = EditorClient::connect(&req2.ipc_addr).unwrap();
        client2.hello(&req2.session_id, &req2.auth_token).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            poll_editor_sessions(&mut app, &ctx);
            if app.editor_sessions.sessions.get(&(target.layer_id, target.effect_uid, target.prop_uid)).is_some_and(|s| s.endpoint.is_connected()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        app.session.script_ui.project_epoch = app.session.script_ui.project_epoch.wrapping_add(1);
        poll_editor_sessions(&mut app, &ctx);
        assert!(!app.editor_sessions.is_open(target.layer_id, target.effect_uid, target.prop_uid));
        client2.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert_eq!(client2.recv().unwrap(), Some(HostToEditor::Close {}));
        drop(client2);
        assert!(!ex_path2.exists());
    }
}
