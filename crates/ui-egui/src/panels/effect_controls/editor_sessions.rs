//! Host lifecycle manager for standalone external editor windows (`External Editor Session`).
//!
//! Each open editor window owns an isolated per-session IPC endpoint (`EditorEndpoint`) and
//! shared frame exchange file (`SessionExchange`), completely decoupled from the helper's main
//! render pipe and `try_take_turn` lock. On `wasm32`, this module compiles to a no-op stub.

#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::*;

#[cfg(target_arch = "wasm32")]
mod web {
    use effectcraft_engine::effects::plugin::EffectPlugin;
    use effectcraft_engine::project::LayerId;

    use crate::EffectcraftApp;

    pub(crate) struct OpenTarget {
        pub layer_id: LayerId,
        pub effect_uid: u64,
        pub prop_uid: u64,
        pub title: String,
        pub effect_id: String,
        pub param_match_id: String,
    }

    #[derive(Default)]
    pub(crate) struct EditorSessions;

    impl EditorSessions {
        pub(crate) fn is_open(&self, _layer_id: LayerId, _effect_uid: u64, _prop_uid: u64) -> bool {
            false
        }

        pub(crate) fn has_pending(&self) -> bool {
            false
        }

        pub(crate) fn close_all_shared(&self) {}

        pub(crate) fn close_all(&mut self) {}
    }

    pub(crate) fn external_editors_enabled() -> bool {
        false
    }

    pub(crate) fn should_use_external_editor(_param_external: bool, _plugin: &dyn EffectPlugin, _param_id: &str) -> bool {
        false
    }

    pub(crate) fn open_or_focus(_app: &mut EffectcraftApp, _ctx: &egui::Context, _target: &OpenTarget) {}

    pub(crate) fn close_session(_app: &mut EffectcraftApp, _layer_id: LayerId, _effect_uid: u64, _prop_uid: u64) {}

    pub(crate) fn poll_editor_sessions(_app: &mut EffectcraftApp, _ctx: &egui::Context) {}
}

#[cfg(target_arch = "wasm32")]
pub(crate) use web::*;
