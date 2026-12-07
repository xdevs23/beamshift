// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api;
use crate::voice_capture::warn_browser_failure;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ModelStatusState {
    installed: Option<bool>,
    revision: u64,
}

impl ModelStatusState {
    fn advance_revision(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    fn accept(&mut self, installed: bool) -> bool {
        let changed = self.installed != Some(installed);
        self.installed = Some(installed);
        changed
    }
}

#[derive(Clone, Copy)]
pub struct VoiceModelStatus {
    state: RwSignal<ModelStatusState>,
}

impl VoiceModelStatus {
    pub fn new(voice_rev: ReadSignal<u64>) -> Self {
        let status = Self {
            state: RwSignal::new(ModelStatusState {
                installed: None,
                revision: 0,
            }),
        };
        let _refreshes_when_voice_changes = Effect::new(move |_| {
            voice_rev.track();
            status.refresh();
        });
        status
    }

    pub fn needs_download(self) -> bool {
        self.state.with(|state| state.installed == Some(false))
    }

    pub fn record(self, installed: bool) {
        self.state.maybe_update(|state| {
            state.advance_revision();
            state.accept(installed)
        });
    }

    pub fn refresh(self) {
        let requested = self.state.update_untracked(|state| {
            state.advance_revision();
            state.revision
        });
        spawn_local(async move {
            match api::fetch_voice_status().await {
                Ok(status) => self.state.maybe_update(|state| {
                    state.revision == requested && state.accept(status.model_installed)
                }),
                Err(error) => {
                    warn_browser_failure("voice model status", &error.to_string().into());
                }
            }
        });
    }
}
