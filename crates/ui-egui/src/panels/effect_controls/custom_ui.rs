use std::hash::{Hash, Hasher};

use super::common::{Actions, gesture_key};
use super::rows::FxScope;
use super::{Align2, Color32, EffectcraftApp, EvalCtx, Layer, Node, PropGroup, Property, Rect, Sense, Stroke, Tokens, Value, json, pos2, vec2, widgets};
use effectcraft_engine::effects::plugin::{
    PluginParams, UiCursor, UiDrawOp, UiEvent, UiEventButton, UiEventKind, UiGradientStop, UiTextAlign, flatten_params, flatten_texts, plugin,
    sanitize_ui_draw_ops,
};
use effectcraft_engine::project::{LayerId, ParamUi};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PopoutKey {
    layer_id: LayerId,
    effect_uid: u64,
    prop_uid: u64,
    title: String,
    effect_id: String,
    param_match_id: String,
}

fn popout_store_id() -> egui::Id {
    egui::Id::unique("ec-custom-ui-popouts")
}

fn is_popped_out(ctx: &egui::Context, layer_id: LayerId, effect_uid: u64, prop_uid: u64) -> bool {
    ctx.data(|d| {
        d.get_temp::<Vec<PopoutKey>>(popout_store_id())
            .is_some_and(|list| list.iter().any(|k| k.layer_id == layer_id && k.effect_uid == effect_uid && k.prop_uid == prop_uid))
    })
}

fn open_popout(ctx: &egui::Context, key: PopoutKey) {
    ctx.data_mut(|d| {
        let mut list = d.get_temp::<Vec<PopoutKey>>(popout_store_id()).unwrap_or_default();
        if !list.iter().any(|k| k.layer_id == key.layer_id && k.effect_uid == key.effect_uid && k.prop_uid == key.prop_uid) {
            list.push(key);
            d.insert_temp(popout_store_id(), list);
        }
    });
    ctx.request_repaint();
}

fn close_popout(ctx: &egui::Context, layer_id: LayerId, effect_uid: u64, prop_uid: u64) {
    ctx.data_mut(|d| {
        let mut list = d.get_temp::<Vec<PopoutKey>>(popout_store_id()).unwrap_or_default();
        list.retain(|k| !(k.layer_id == layer_id && k.effect_uid == effect_uid && k.prop_uid == prop_uid));
        d.insert_temp(popout_store_id(), list);
    });
    ctx.request_repaint();
}

fn toggle_popout(ctx: &egui::Context, key: PopoutKey) {
    ctx.data_mut(|d| {
        let mut list = d.get_temp::<Vec<PopoutKey>>(popout_store_id()).unwrap_or_default();
        if let Some(idx) = list.iter().position(|k| k.layer_id == key.layer_id && k.effect_uid == key.effect_uid && k.prop_uid == key.prop_uid) {
            list.remove(idx);
        } else {
            list.push(key);
        }
        d.insert_temp(popout_store_id(), list);
    });
    ctx.request_repaint();
}

pub(super) fn find_effect_group(layer: &Layer, effect_uid: u64) -> Option<&PropGroup> {
    let fx_root = layer.props.children.iter().find_map(|n| match n {
        Node::Group(g) if g.match_id == "effects" => Some(g),
        _ => None,
    })?;
    fx_root.children.iter().find_map(|n| match n {
        Node::Group(g) if g.uid == effect_uid => Some(g),
        _ => None,
    })
}

/// Render any open standalone pop-out windows for `custom_ui` parameters (like Optical Flares / Element 3D).
pub(crate) fn draw_popouts(app: &mut EffectcraftApp, ctx: &egui::Context) {
    let list = ctx.data(|d| d.get_temp::<Vec<PopoutKey>>(popout_store_id()).unwrap_or_default());
    if list.is_empty() {
        return;
    }
    let Some(comp_id) = app.session.active_comp_id() else { return };
    let Some(comp) = app.session.project.comp(comp_id).cloned() else { return };
    let snap_project = app.session.project.clone();
    let cur_time = app.session.time();
    let mut keep = Vec::with_capacity(list.len());
    for key in list {
        let Some(layer) = comp.layer(key.layer_id).cloned() else {
            continue;
        };
        let Some(fx_group) = find_effect_group(&layer, key.effect_uid).cloned() else {
            continue;
        };
        let Some(prop) = find_prop_by_match_id(&fx_group, &key.param_match_id).cloned() else {
            continue;
        };
        let ectx = EvalCtx {
            project: &snap_project,
            comp_id,
            comp: &comp,
            time: cur_time,
            expr: None,
            footage: None,
            property_overrides: &[],
            media_overrides: &[],
            reads: None,
        };
        let t = app.tokens;
        let pop_size = match prop.ui {
            ParamUi::CustomUi { popout_size: Some([w, h]), .. } if w.is_finite() && h.is_finite() => [w.clamp(320.0, 3840.0), h.clamp(220.0, 2160.0)],
            _ => [960.0, 600.0],
        };
        let vp_id = egui::ViewportId::from_hash_of(("ec-cui-popout", key.layer_id.0, key.effect_uid, key.prop_uid));
        let win_id = egui::Id::unique(("ec-cui-win", key.layer_id.0, key.effect_uid, key.prop_uid));
        let builder = egui::ViewportBuilder::default().with_title(key.title.clone()).with_inner_size(pop_size).with_min_inner_size([320.0, 220.0]);
        let mut closed = false;
        let mut plugin_close_req = false;
        let mut actions: Actions = vec![];
        let force_embedded = std::env::var_os("EFFECTCRAFT_POPOUT_EMBEDDED").is_some();

        let mut draw_in_ui = |ui: &mut egui::Ui, app: &mut EffectcraftApp, actions: &mut Actions, close_req: &mut bool| {
            let gr = ui.max_rect();
            let p = ui.painter().clone();
            let fx_scope = FxScope { effect: &key.effect_id, root: &fx_group, path: String::new() };
            let cx = CustomUiRowCx { p: &p, layer: &layer, prop: &prop, fx: &fx_scope, ectx: &ectx, r: gr, x0: 0.0 };
            render_canvas(app, ui, &cx, actions, true, 1024, close_req);
        };

        if force_embedded {
            let mut win_open = true;
            egui::Window::new(&key.title)
                .id(win_id)
                .default_size(pop_size)
                .min_size([320.0, 220.0])
                .resizable(true)
                .collapsible(false)
                .open(&mut win_open)
                .frame(egui::Frame::window(&ctx.global_style()).fill(t.panel_bg).inner_margin(egui::Margin::same(8)))
                .show(ctx, |ui| {
                    let avail = ui.available_size();
                    ui.allocate_ui(avail, |ui| {
                        draw_in_ui(ui, app, &mut actions, &mut plugin_close_req);
                    });
                });
            if !win_open || plugin_close_req {
                closed = true;
            }
        } else {
            ctx.show_viewport_immediate(vp_id, builder, |vctx, class| {
                if class == egui::ViewportClass::EmbeddedWindow {
                    let mut win_open = true;
                    egui::Window::new(&key.title)
                        .id(win_id)
                        .default_size(pop_size)
                        .min_size([320.0, 220.0])
                        .resizable(true)
                        .collapsible(false)
                        .open(&mut win_open)
                        .frame(egui::Frame::window(&vctx.global_style()).fill(t.panel_bg).inner_margin(egui::Margin::same(8)))
                        .show(vctx, |ui| {
                            let avail = ui.available_size();
                            ui.allocate_ui(avail, |ui| {
                                draw_in_ui(ui, app, &mut actions, &mut plugin_close_req);
                            });
                        });
                    if !win_open || plugin_close_req {
                        closed = true;
                    }
                } else {
                    egui::CentralPanel::default().frame(egui::Frame::NONE.fill(t.panel_bg).inner_margin(egui::Margin::same(8))).show(vctx, |ui| {
                        draw_in_ui(ui, app, &mut actions, &mut plugin_close_req);
                    });
                    if plugin_close_req {
                        vctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        closed = true;
                    } else if vctx.input(|i| i.viewport().close_requested()) {
                        closed = true;
                    }
                }
            });
        }
        if !actions.is_empty() {
            if ctx.input(|i| i.pointer.primary_down()) && actions.iter().any(|(id, _)| id == "prop.set") {
                app.ui.viewer.property_interacting = true;
            }
            for (id, params) in actions {
                if let Err(e) = crate::menus::invoke(app, ctx, &id, params) {
                    app.ui.status = e;
                }
            }
            ctx.request_repaint();
            if !force_embedded {
                ctx.request_repaint_of(vp_id);
            }
        }
        if !closed {
            keep.push(key);
        }
    }
    ctx.data_mut(|d| d.insert_temp(popout_store_id(), keep));
}

/// Whether a `ParamUi::CustomUi` canvas is expanded.
pub(super) fn is_open(app: &EffectcraftApp, uid: u64, expanded_default: bool) -> bool {
    if expanded_default { !app.ui.fx_closed.contains(&uid) } else { app.ui.fx_slider_open.contains(&uid) }
}

/// Twirl toggle in the property row for a `ParamUi::CustomUi` parameter.
pub(super) fn value_custom_ui(app: &mut EffectcraftApp, ui: &mut egui::Ui, swr: Rect, cy: f32, uid: u64, name: &str, expanded_default: bool) {
    let t = app.tokens;
    let open = is_open(app, uid, expanded_default);
    let tw = Rect::from_center_size(pos2(swr.min.x - 9.0, cy), vec2(10.0, 10.0));
    if widgets::twirl(ui, tw, open, egui::Id::unique(("ec-cui-tw", uid)), &t).clicked() {
        if expanded_default {
            if open {
                app.ui.fx_closed.insert(uid);
            } else {
                app.ui.fx_closed.remove(&uid);
            }
        } else if open {
            app.ui.fx_slider_open.remove(&uid);
        } else {
            app.ui.fx_slider_open.insert(uid);
        }
    }
    app.auto.add(&format!("effectControls.prop.{uid}.twirl"), tw, name);
}

pub(super) struct CustomUiRowCx<'a> {
    pub p: &'a egui::Painter,
    pub layer: &'a Layer,
    pub prop: &'a Property,
    pub fx: &'a FxScope<'a>,
    pub ectx: &'a EvalCtx<'a>,
    pub r: Rect,
    pub x0: f32,
}

/// Render and handle interaction for a plug-in's `custom_ui` canvas below its property row.
pub(super) fn custom_ui_row(app: &mut EffectcraftApp, ui: &mut egui::Ui, cx: &CustomUiRowCx<'_>, actions: &mut Actions) {
    let mut unused_close = false;
    render_canvas(app, ui, cx, actions, false, 512, &mut unused_close);
}

fn render_canvas(
    app: &mut EffectcraftApp,
    ui: &mut egui::Ui,
    cx: &CustomUiRowCx<'_>,
    actions: &mut Actions,
    in_popout: bool,
    max_tex_dim: u32,
    popout_close_req: &mut bool,
) {
    let CustomUiRowCx { p, layer, prop, fx, ectx, r, x0 } = *cx;
    let t = app.tokens;
    let uid = prop.uid;
    let (left, right, top, bot) = if in_popout {
        (r.min.x, r.max.x.max(r.min.x + 24.0), r.min.y, r.max.y.max(r.min.y + 24.0))
    } else {
        let l = (r.min.x + x0).min(r.max.x - 40.0);
        let ri = (r.max.x - 6.0).max(l + 24.0);
        (l, ri, r.min.y + 2.0, (r.max.y - 2.0).max(r.min.y + 24.0))
    };
    let gr = Rect::from_min_max(pos2(left, top), pos2(right, bot));

    let Some(pl) = plugin(fx.effect) else { return };
    let m = pl.manifest();
    let param_id = prop.match_id.as_str();
    let params_map = effectcraft_engine::effects::flatten_params(fx.root, &mut |pr| ectx.value(layer, pr));
    let layer_size = ectx.effect_bounds(layer).0;
    let flat = flatten_params(m, &params_map, [0.0, 0.0], 1.0, layer_size);
    let texts = flatten_texts(m, &params_map);
    let pp = PluginParams { manifest: m, flat: &flat, texts: &texts };
    let layer_time = layer.layer_time(ectx.time).seconds();
    let state = match ectx.value(layer, prop) {
        Value::Str(s) => s,
        _ => String::new(),
    };
    let hist = super::editors::frame_histogram(app, ui.ctx());
    let hist_ref = hist.as_deref();

    let clipped = p.with_clip_rect(gr);

    // 1. Optional RGBA8 pixel layer (cached by inputs + size + frame histogram; safe across helper busy states).
    let px_w = (gr.width().round().max(1.0) as u32).min(max_tex_dim);
    let px_h = (gr.height().round().max(1.0) as u32).min(max_tex_dim);
    let cache_key = compute_pixel_cache_key(fx.root.uid, uid, &flat, &state, px_w, px_h, hist_ref);
    let tex_id = egui::Id::unique(("ec-custom-ui-tex", uid, in_popout));
    let cached = ui.ctx().data(|d| d.get_temp::<(u64, Option<egui::TextureHandle>)>(tex_id));
    let tex_opt = match cached {
        Some((k, tex)) if k == cache_key => tex,
        prev => {
            match pl.ui_pixels(param_id, &pp, layer_time, px_w, px_h, &state, hist_ref) {
                Ok(Some(rgba)) if rgba.len() == (px_w as usize) * (px_h as usize) * 4 => {
                    let image = egui::ColorImage::from_rgba_unmultiplied([px_w as usize, px_h as usize], &rgba);
                    let handle = match prev.and_then(|(_, t)| t) {
                        Some(mut h) => {
                            h.set(image, egui::TextureOptions::LINEAR);
                            h
                        }
                        None => ui.ctx().load_texture(format!("ec-custom-ui-{uid}-{}", usize::from(in_popout)), image, egui::TextureOptions::LINEAR),
                    };
                    let next_tex = Some(handle);
                    ui.ctx().data_mut(|d| d.insert_temp(tex_id, (cache_key, next_tex.clone())));
                    next_tex
                }
                Ok(None) | Ok(Some(_)) => {
                    ui.ctx().data_mut(|d| d.insert_temp(tex_id, (cache_key, None::<egui::TextureHandle>)));
                    None
                }
                Err(_) => {
                    // Keep last rendered texture while helper is busy rendering a frame.
                    ui.ctx().request_repaint();
                    prev.and_then(|(_, t)| t)
                }
            }
        }
    };
    if let Some(tex) = tex_opt {
        clipped.image(tex.id(), gr, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
    }

    // 2. Vector draw list (`ec_ui_draw`), cached by input/size key to avoid idle IPC.
    let ops_key = (cache_key, gr.width().round().to_bits(), gr.height().round().to_bits());
    let ops_id = egui::Id::unique(("ec-custom-ui-ops", uid, in_popout));
    let cached_ops = ui.ctx().data(|d| d.get_temp::<((u64, u32, u32), Vec<UiDrawOp>)>(ops_id));
    let ops_to_draw = match cached_ops {
        Some((k, ops)) if k == ops_key => ops,
        prev => match pl.ui_draw(param_id, &pp, layer_time, [gr.width(), gr.height()], &state, hist_ref) {
            Ok(raw_ops) => {
                let ops = sanitize_ui_draw_ops(raw_ops);
                ui.ctx().data_mut(|d| d.insert_temp(ops_id, (ops_key, ops.clone())));
                ops
            }
            Err(_) => {
                ui.ctx().request_repaint();
                prev.map(|(_, o)| o).unwrap_or_default()
            }
        },
    };
    paint_ops(&clipped, gr, &ops_to_draw);

    // 3. Pointer / scroll interaction (`ec_ui_event`).
    // Register the canvas interaction BEFORE the inline pop-out button so egui hit-tests the
    // pop-out button on top of the canvas instead of letting `gr` swallow its clicks.
    let gid = egui::Id::unique(("ec-custom-ui", uid, in_popout));
    let resp = ui.interact(gr, gid, Sense::click_and_drag());
    if !in_popout {
        app.auto.add(&format!("effectControls.prop.{uid}.customUi"), gr, &prop.name);
    }

    // Inline pop-out button (↗) to open this `custom_ui` in its own standalone OS window
    // (or launch a plugin-owned external editor window when declared).
    let (allow_popout, param_external) = match prop.ui {
        ParamUi::CustomUi { popout, external_editor, .. } => (popout, external_editor),
        _ => (true, false),
    };
    let use_external = super::editor_sessions::should_use_external_editor(param_external, pl.as_ref(), param_id);
    let show_pop_btn = !in_popout && allow_popout && gr.width() > 64.0 && gr.height() > 28.0;
    let pop_ctx = PopBtnCx { gr, resp: &resp, use_external, layer_id: layer.id, fx, prop, param_id };
    let (over_pop_btn, pop_clicked) = if show_pop_btn { draw_popout_button(app, ui, p, &pop_ctx) } else { (false, false) };
    if pop_clicked {
        return;
    }

    let events_to_send = collect_ui_events(ui, gr, gid, &resp, over_pop_btn);

    for (evt, merge_key) in events_to_send {
        if let Ok(reply) = pl.ui_event(param_id, &pp, layer_time, &state, &evt) {
            if let Some(cur) = reply.cursor {
                ui.ctx().set_cursor_icon(map_cursor(cur));
            }
            for upd in reply.set_params {
                if let Some(target) = find_prop_by_match_id(fx.root, &upd.id) {
                    actions.push((
                        "prop.set".into(),
                        json!({
                            "layer": layer.id.0,
                            "prop": target.uid,
                            "value": upd.value,
                            "merge": merge_key,
                            "selected": true,
                        }),
                    ));
                }
            }
            let open_cx = OpenActionCx { layer_id: layer.id, fx, prop, param_id, use_external, in_popout };
            apply_ui_event_open_action(app, ui.ctx(), &open_cx, reply.open_external_editor, reply.open_popout, popout_close_req);
            if reply.repaint {
                ui.ctx().request_repaint();
            }
        }
    }
    if in_popout {
        // Ignore unused variable warning if any.
        let _ = (t, fx);
    }
}

fn collect_ui_events(ui: &egui::Ui, gr: Rect, gid: egui::Id, resp: &egui::Response, over_pop_btn: bool) -> Vec<(UiEvent, Option<String>)> {
    if over_pop_btn {
        return Vec::new();
    }
    let (shift, alt, ctrl, scroll_delta, any_pressed, any_released) = ui.input(|i| {
        (
            i.modifiers.shift,
            i.modifiers.alt,
            i.modifiers.command || i.modifiers.ctrl,
            i.smooth_scroll_delta,
            i.pointer.primary_pressed() || i.pointer.secondary_pressed() || i.pointer.button_pressed(egui::PointerButton::Middle),
            i.pointer.any_released(),
        )
    });
    let pointer_pos = resp.interact_pointer_pos().or_else(|| resp.hover_pos());
    let local = pointer_pos.map(|pt| pt - gr.min).unwrap_or_default();
    let btn = if resp.clicked_by(egui::PointerButton::Secondary) || ui.input(|i| i.pointer.secondary_down() || i.pointer.secondary_pressed()) {
        UiEventButton::Secondary
    } else if resp.clicked_by(egui::PointerButton::Middle) || ui.input(|i| i.pointer.middle_down() || i.pointer.button_pressed(egui::PointerButton::Middle)) {
        UiEventButton::Middle
    } else if resp.dragged() || resp.clicked() || any_pressed {
        UiEventButton::Primary
    } else {
        UiEventButton::None
    };

    let make_event = |kind: UiEventKind, dx: f32, dy: f32, sx: f32, sy: f32| UiEvent {
        kind,
        x: local.x,
        y: local.y,
        dx,
        dy,
        width: gr.width(),
        height: gr.height(),
        button: btn,
        shift,
        alt,
        ctrl,
        scroll_x: sx,
        scroll_y: sy,
    };

    let mut events_to_send = Vec::new();
    if resp.double_clicked() {
        events_to_send.push((make_event(UiEventKind::DoubleClick, 0.0, 0.0, 0.0, 0.0), None));
    } else if resp.hovered() && any_pressed {
        events_to_send.push((make_event(UiEventKind::Down, 0.0, 0.0, 0.0, 0.0), Some(gesture_key(ui, gid, true))));
    } else if resp.dragged() {
        let d = resp.drag_delta();
        events_to_send.push((make_event(UiEventKind::Drag, d.x, d.y, 0.0, 0.0), Some(gesture_key(ui, gid, false))));
    } else if resp.drag_stopped() || (resp.hovered() && any_released) {
        events_to_send.push((make_event(UiEventKind::Up, 0.0, 0.0, 0.0, 0.0), None));
    } else if resp.hovered() && (scroll_delta.x.abs() > 0.1 || scroll_delta.y.abs() > 0.1) {
        events_to_send.push((make_event(UiEventKind::Scroll, 0.0, 0.0, scroll_delta.x, scroll_delta.y), None));
    } else if resp.hovered() {
        events_to_send.push((make_event(UiEventKind::Hover, 0.0, 0.0, 0.0, 0.0), None));
    }
    events_to_send
}

struct PopBtnCx<'a> {
    gr: Rect,
    resp: &'a egui::Response,
    use_external: bool,
    layer_id: LayerId,
    fx: &'a FxScope<'a>,
    prop: &'a Property,
    param_id: &'a str,
}

fn draw_popout_button(app: &mut EffectcraftApp, ui: &mut egui::Ui, p: &egui::Painter, cx: &PopBtnCx<'_>) -> (bool, bool) {
    let t = app.tokens;
    let uid = cx.prop.uid;
    let pop_btn = Rect::from_min_size(pos2(cx.gr.max.x - 22.0, cx.gr.min.y + 4.0), vec2(18.0, 18.0));
    let popped =
        if cx.use_external { app.editor_sessions.is_open(cx.layer_id, cx.fx.root.uid, uid) } else { is_popped_out(ui.ctx(), cx.layer_id, cx.fx.root.uid, uid) };
    let pop_resp = ui.interact(pop_btn, egui::Id::unique(("ec-cui-pop", uid)), Sense::click());
    let bg = if popped {
        t.accent.gamma_multiply(0.85)
    } else if pop_resp.hovered() {
        Color32::from_rgba_unmultiplied(60, 68, 82, 220)
    } else {
        Color32::from_rgba_unmultiplied(24, 28, 36, 175)
    };
    p.rect_filled(pop_btn, 3.0, bg);
    p.rect_stroke(pop_btn, 3.0, Stroke::new(1.0, t.separator), egui::StrokeKind::Inside);
    p.text(pop_btn.center(), Align2::CENTER_CENTER, "↗", Tokens::ui(11.0), Color32::WHITE);
    let tip = if cx.use_external {
        if popped { "聚焦外部编辑器窗口" } else { "打开外部编辑器窗口" }
    } else if popped {
        "关闭独立窗口"
    } else {
        "在独立窗口中打开"
    };
    pop_resp.clone().on_hover_text(tip);
    let over = pop_resp.hovered()
        || cx.resp.hover_pos().is_some_and(|hp| pop_btn.contains(hp))
        || cx.resp.interact_pointer_pos().is_some_and(|hp| pop_btn.contains(hp));
    if !pop_resp.clicked() {
        return (over, false);
    }
    let title = format!("{} — {}", cx.fx.root.name, cx.prop.name);
    if cx.use_external {
        super::editor_sessions::open_or_focus(
            app,
            ui.ctx(),
            &super::editor_sessions::OpenTarget {
                layer_id: cx.layer_id,
                effect_uid: cx.fx.root.uid,
                prop_uid: uid,
                title,
                effect_id: cx.fx.effect.to_string(),
                param_match_id: cx.param_id.to_string(),
            },
        );
    } else {
        toggle_popout(
            ui.ctx(),
            PopoutKey {
                layer_id: cx.layer_id,
                effect_uid: cx.fx.root.uid,
                prop_uid: uid,
                title,
                effect_id: cx.fx.effect.to_string(),
                param_match_id: cx.param_id.to_string(),
            },
        );
    }
    ui.ctx().request_repaint();
    (over, true)
}

struct OpenActionCx<'a> {
    layer_id: LayerId,
    fx: &'a FxScope<'a>,
    prop: &'a Property,
    param_id: &'a str,
    use_external: bool,
    in_popout: bool,
}

fn apply_ui_event_open_action(
    app: &mut EffectcraftApp,
    ctx: &egui::Context,
    cx: &OpenActionCx<'_>,
    open_external: Option<bool>,
    open_pop: Option<bool>,
    popout_close_req: &mut bool,
) {
    let uid = cx.prop.uid;
    let target = || super::editor_sessions::OpenTarget {
        layer_id: cx.layer_id,
        effect_uid: cx.fx.root.uid,
        prop_uid: uid,
        title: format!("{} — {}", cx.fx.root.name, cx.prop.name),
        effect_id: cx.fx.effect.to_string(),
        param_match_id: cx.param_id.to_string(),
    };
    if let Some(open) = open_external {
        if open && super::editor_sessions::external_editors_enabled() {
            super::editor_sessions::open_or_focus(app, ctx, &target());
        } else if !open {
            super::editor_sessions::close_session(app, cx.layer_id, cx.fx.root.uid, uid);
        }
        ctx.request_repaint();
        return;
    }
    match (open_pop, cx.use_external, cx.in_popout) {
        (Some(true), true, _) => {
            super::editor_sessions::open_or_focus(app, ctx, &target());
            ctx.request_repaint();
        }
        (Some(false), true, _) => {
            super::editor_sessions::close_session(app, cx.layer_id, cx.fx.root.uid, uid);
            ctx.request_repaint();
        }
        (Some(true), false, false) => {
            open_popout(
                ctx,
                PopoutKey {
                    layer_id: cx.layer_id,
                    effect_uid: cx.fx.root.uid,
                    prop_uid: uid,
                    title: format!("{} — {}", cx.fx.root.name, cx.prop.name),
                    effect_id: cx.fx.effect.to_string(),
                    param_match_id: cx.param_id.to_string(),
                },
            );
            ctx.request_repaint();
        }
        (Some(false), false, true) => {
            *popout_close_req = true;
            ctx.request_repaint();
        }
        (Some(false), false, false) => {
            close_popout(ctx, cx.layer_id, cx.fx.root.uid, uid);
            ctx.request_repaint();
        }
        _ => {}
    }
}

fn compute_pixel_cache_key(effect_uid: u64, prop_uid: u64, flat: &[f64], state: &str, w: u32, h: u32, hist: Option<&[[u32; 256]; 5]>) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    effect_uid.hash(&mut hasher);
    prop_uid.hash(&mut hasher);
    w.hash(&mut hasher);
    h.hash(&mut hasher);
    state.hash(&mut hasher);
    for &v in flat {
        v.to_bits().hash(&mut hasher);
    }
    if let Some(h_arr) = hist {
        (h_arr as *const [[u32; 256]; 5] as usize).hash(&mut hasher);
    }
    hasher.finish()
}

pub(super) fn find_prop_by_match_id<'a>(g: &'a PropGroup, id: &str) -> Option<&'a Property> {
    for node in &g.children {
        match node {
            Node::Prop(p) if p.match_id == id => return Some(p),
            Node::Group(sub) => {
                if let Some(found) = find_prop_by_match_id(sub, id) {
                    return Some(found);
                }
            }
            _ => {}
        }
    }
    None
}

fn map_cursor(c: UiCursor) -> egui::CursorIcon {
    match c {
        UiCursor::Default => egui::CursorIcon::Default,
        UiCursor::Pointer => egui::CursorIcon::PointingHand,
        UiCursor::Grab => egui::CursorIcon::Grab,
        UiCursor::Grabbing => egui::CursorIcon::Grabbing,
        UiCursor::Crosshair => egui::CursorIcon::Crosshair,
        UiCursor::Move => egui::CursorIcon::Move,
        UiCursor::ResizeHorizontal => egui::CursorIcon::ResizeHorizontal,
        UiCursor::ResizeVertical => egui::CursorIcon::ResizeVertical,
    }
}

fn to_color32(c: [f32; 4]) -> Color32 {
    Color32::from_rgba_unmultiplied(
        (c[0].clamp(0.0, 1.0) * 255.0).round() as u8,
        (c[1].clamp(0.0, 1.0) * 255.0).round() as u8,
        (c[2].clamp(0.0, 1.0) * 255.0).round() as u8,
        (c[3].clamp(0.0, 1.0) * 255.0).round() as u8,
    )
}

fn paint_ops(base_painter: &egui::Painter, gr: Rect, ops: &[UiDrawOp]) {
    let origin = gr.min;
    let mut clip_stack: Vec<Rect> = vec![gr];
    let mut painter = base_painter.clone();
    let pt = |p: [f32; 2]| pos2(origin.x + p[0], origin.y + p[1]);

    for op in ops {
        match op {
            UiDrawOp::Clip { min, max } => {
                let r = Rect::from_min_max(pt(*min), pt(*max));
                let next = clip_stack.last().copied().unwrap_or(gr).intersect(r);
                clip_stack.push(next);
                painter = base_painter.with_clip_rect(next);
            }
            UiDrawOp::Unclip => {
                if clip_stack.len() > 1 {
                    clip_stack.pop();
                }
                let top = clip_stack.last().copied().unwrap_or(gr);
                painter = base_painter.with_clip_rect(top);
            }
            UiDrawOp::Rect { min, max, fill, stroke, stroke_width, rounding } => {
                let r = Rect::from_min_max(pt(*min), pt(*max));
                if let Some(f) = fill {
                    painter.rect_filled(r, *rounding, to_color32(*f));
                }
                if let Some(s) = stroke {
                    painter.rect_stroke(r, *rounding, Stroke::new(*stroke_width, to_color32(*s)), egui::StrokeKind::Inside);
                }
            }
            UiDrawOp::LinearGradient { min, max, from, to, stops, rounding } => {
                let r = Rect::from_min_max(pt(*min), pt(*max));
                paint_linear_gradient(&painter, r, pt(*from), pt(*to), stops, *rounding);
            }
            UiDrawOp::Circle { center, radius, fill, stroke, stroke_width } => {
                let c = pt(*center);
                if let Some(f) = fill {
                    painter.circle_filled(c, *radius, to_color32(*f));
                }
                if let Some(s) = stroke {
                    painter.circle_stroke(c, *radius, Stroke::new(*stroke_width, to_color32(*s)));
                }
            }
            UiDrawOp::Arc { center, radius, start_angle, end_angle, color, width } => {
                let c = pt(*center);
                let span = (end_angle - start_angle).abs();
                let steps = ((span * (*radius)).ceil() as usize / 3).clamp(8, 128);
                let mut pts = Vec::with_capacity(steps + 1);
                for i in 0..=steps {
                    let t = i as f32 / steps as f32;
                    let a = start_angle + (end_angle - start_angle) * t;
                    pts.push(pos2(c.x + radius * a.cos(), c.y + radius * a.sin()));
                }
                painter.add(egui::Shape::line(pts, Stroke::new(*width, to_color32(*color))));
            }
            UiDrawOp::Polyline { points, fill, stroke, stroke_width, closed, dashed } => {
                let pts: Vec<egui::Pos2> = points.iter().map(|p| pt(*p)).collect();
                if let Some(f) = fill
                    && pts.len() >= 3
                {
                    painter.add(egui::Shape::convex_polygon(pts.clone(), to_color32(*f), Stroke::NONE));
                }
                if let Some(s) = stroke {
                    let st = Stroke::new(*stroke_width, to_color32(*s));
                    if *dashed {
                        paint_dashed(&painter, &pts, st, *closed);
                    } else if *closed {
                        painter.add(egui::Shape::closed_line(pts, st));
                    } else {
                        painter.add(egui::Shape::line(pts, st));
                    }
                }
            }
            UiDrawOp::Bezier { p0, c1, c2, p1, color, width } => {
                let (a, b, c, d) = (pt(*p0), pt(*c1), pt(*c2), pt(*p1));
                let steps = 24;
                let mut pts = Vec::with_capacity(steps + 1);
                for i in 0..=steps {
                    let t = i as f32 / steps as f32;
                    let u = 1.0 - t;
                    let w0 = u * u * u;
                    let w1 = 3.0 * u * u * t;
                    let w2 = 3.0 * u * t * t;
                    let w3 = t * t * t;
                    pts.push(pos2(w0 * a.x + w1 * b.x + w2 * c.x + w3 * d.x, w0 * a.y + w1 * b.y + w2 * c.y + w3 * d.y));
                }
                painter.add(egui::Shape::line(pts, Stroke::new(*width, to_color32(*color))));
            }
            UiDrawOp::Mesh { vertices, indices } => {
                let mut mesh = egui::Mesh::default();
                for v in vertices {
                    mesh.colored_vertex(pt([v[0], v[1]]), to_color32([v[2], v[3], v[4], v[5]]));
                }
                mesh.indices.extend_from_slice(indices);
                painter.add(egui::Shape::mesh(mesh));
            }
            UiDrawOp::Text { at, text, size, color, align, mono } => {
                let anchor = match align {
                    UiTextAlign::Left => Align2::LEFT_CENTER,
                    UiTextAlign::Center => Align2::CENTER_CENTER,
                    UiTextAlign::Right => Align2::RIGHT_CENTER,
                };
                let font = if *mono { Tokens::mono(*size) } else { Tokens::ui(*size) };
                painter.text(pt(*at), anchor, text, font, to_color32(*color));
            }
        }
    }
}

fn paint_dashed(painter: &egui::Painter, pts: &[egui::Pos2], stroke: Stroke, closed: bool) {
    let mut prev = None;
    for p in pts {
        if let Some(a) = prev {
            paint_dash_seg(painter, a, *p, stroke);
        }
        prev = Some(*p);
    }
    if closed && pts.len() >= 2 {
        paint_dash_seg(painter, pts[pts.len() - 1], pts[0], stroke);
    }
}

fn paint_dash_seg(painter: &egui::Painter, a: egui::Pos2, b: egui::Pos2, stroke: Stroke) {
    let delta = b - a;
    let len = delta.length();
    if len <= 0.5 {
        return;
    }
    let dir = delta / len;
    let mut t = 0.0;
    while t < len {
        let end = (t + 4.0).min(len);
        painter.line_segment([a + dir * t, a + dir * end], stroke);
        t += 7.0;
    }
}

fn eval_gradient(stops: &[UiGradientStop], t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    if stops.len() == 1 || t <= stops[0].t {
        return to_color32(stops[0].color);
    }
    for win in stops.windows(2) {
        let (a, b) = (win[0], win[1]);
        if t <= b.t {
            let span = (b.t - a.t).max(1e-6);
            let f = (t - a.t) / span;
            let c = [
                a.color[0] + (b.color[0] - a.color[0]) * f,
                a.color[1] + (b.color[1] - a.color[1]) * f,
                a.color[2] + (b.color[2] - a.color[2]) * f,
                a.color[3] + (b.color[3] - a.color[3]) * f,
            ];
            return to_color32(c);
        }
    }
    to_color32(stops[stops.len() - 1].color)
}

fn paint_linear_gradient(painter: &egui::Painter, r: Rect, from: egui::Pos2, to: egui::Pos2, stops: &[UiGradientStop], rounding: f32) {
    if !r.is_positive() {
        return;
    }
    let axis = to - from;
    let len2 = axis.length_sq();
    let grad_painter = if rounding > 0.0 { painter.with_clip_rect(r) } else { painter.clone() };
    let steps = 24usize;
    let mut mesh = egui::Mesh::default();
    if len2 < 1e-4 {
        let c = eval_gradient(stops, 0.0);
        grad_painter.rect_filled(r, rounding, c);
        return;
    }
    let horizontal = axis.x.abs() >= axis.y.abs();
    for i in 0..=steps {
        let frac = i as f32 / steps as f32;
        let (p0, p1) = if horizontal {
            let x = r.min.x + r.width() * frac;
            (pos2(x, r.min.y), pos2(x, r.max.y))
        } else {
            let y = r.min.y + r.height() * frac;
            (pos2(r.min.x, y), pos2(r.max.x, y))
        };
        let t0 = ((p0 - from).dot(axis) / len2).clamp(0.0, 1.0);
        let t1 = ((p1 - from).dot(axis) / len2).clamp(0.0, 1.0);
        let base = mesh.vertices.len() as u32;
        mesh.colored_vertex(p0, eval_gradient(stops, t0));
        mesh.colored_vertex(p1, eval_gradient(stops, t1));
        if i > 0 {
            mesh.add_triangle(base - 2, base - 1, base);
            mesh.add_triangle(base - 1, base + 1, base);
        }
    }
    grad_painter.add(egui::Shape::mesh(mesh));
}
