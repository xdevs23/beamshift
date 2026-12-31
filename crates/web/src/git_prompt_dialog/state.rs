// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    GitPromptKind, GitPromptOperationWire, GitPromptRecord, GitPromptRespondActionWire,
    GitPromptRespondRequest,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::access::AccessCtx;
use crate::api;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct PromptFormState {
    active_id: Option<String>,
    pub(super) input: String,
    pub(super) reveal_secret: bool,
    pub(super) error: Option<String>,
}

impl PromptFormState {
    pub(super) fn sync_for_active(&mut self, next_id: Option<&str>) {
        if self.active_id.as_deref() != next_id {
            self.active_id = next_id.map(str::to_owned);
            self.input.clear();
            self.reveal_secret = false;
            self.error = None;
        }
    }

    pub(super) fn toggle_secret_visibility(&mut self) {
        self.reveal_secret = !self.reveal_secret;
    }
}

#[derive(Clone, Copy)]
pub struct GitPromptCtx {
    pub(super) prompts: RwSignal<Vec<GitPromptRecord>>,
    pub(super) form: RwSignal<PromptFormState>,
    pub(super) submitting: RwSignal<Option<GitPromptRespondActionWire>>,
    show_toast: Callback<(String, bool)>,
}

impl GitPromptCtx {
    #[must_use]
    pub fn new(show_toast: Callback<(String, bool)>) -> Self {
        Self {
            prompts: RwSignal::new(Vec::new()),
            form: RwSignal::new(PromptFormState::default()),
            submitting: RwSignal::new(None),
            show_toast,
        }
    }

    #[must_use]
    pub fn has_prompt(self) -> bool {
        self.prompts.with(|list| !list.is_empty())
    }

    #[must_use]
    pub fn active_prompt(self) -> Option<GitPromptRecord> {
        self.prompts.with(|list| list.first().cloned())
    }

    #[must_use]
    pub fn prompt_count(self) -> usize {
        self.prompts.with(Vec::len)
    }

    pub(super) fn apply_prompts(self, next: Vec<GitPromptRecord>) {
        if self.prompts.with_untracked(|current| *current == next) {
            return;
        }
        let next_active_id = next.first().map(|item| item.id.clone());
        self.prompts.set(next);
        self.form
            .update(|state| state.sync_for_active(next_active_id.as_deref()));
    }

    fn remove_prompt(self, id: &str) {
        let mut next_active = None;
        self.prompts.update(|list| {
            list.retain(|item| item.id != id);
            next_active = list.first().map(|item| item.id.clone());
        });
        self.form
            .update(|state| state.sync_for_active(next_active.as_deref()));
    }

    pub fn submit_active(self) {
        if self.submitting.get_untracked().is_some() {
            return;
        }
        let Some(prompt) = self.prompts.with_untracked(|list| list.first().cloned()) else {
            return;
        };
        let input = self.form.with_untracked(|state| state.input.clone());
        if !can_submit_prompt(&prompt.kind, &input) {
            self.form
                .update(|state| state.error = Some(String::from("Enter a value to continue.")));
            return;
        }
        let value = match &prompt.kind {
            GitPromptKind::HostKeyConfirm { .. } | GitPromptKind::Confirm => None,
            GitPromptKind::Notice => return,
            GitPromptKind::Secret | GitPromptKind::Text | GitPromptKind::Unknown => Some(input),
        };
        self.send_decision(prompt.id, GitPromptRespondActionWire::Submit, value);
    }

    pub fn cancel_active(self) {
        if self.submitting.get_untracked().is_some() {
            return;
        }
        let Some(prompt) = self.prompts.with_untracked(|list| list.first().cloned()) else {
            return;
        };
        self.send_decision(prompt.id, GitPromptRespondActionWire::Cancel, None);
    }

    fn send_decision(
        self,
        prompt_id: String,
        action: GitPromptRespondActionWire,
        value: Option<String>,
    ) {
        self.form.update(|state| state.error = None);
        self.submitting.set(Some(action));
        let request = GitPromptRespondRequest { action, value };
        spawn_local(async move {
            let outcome = api::respond_git_prompt(&prompt_id, &request).await;
            if self.submitting.try_set(None).is_some() {
                return;
            }
            match outcome {
                Ok(_) => {
                    self.remove_prompt(&prompt_id);
                }
                Err(err) => {
                    let message = err.to_string();
                    if is_gone_prompt_error(&err) {
                        self.remove_prompt(&prompt_id);
                    } else if self
                        .form
                        .try_update(|state| state.error = Some(message.clone()))
                        .is_none()
                    {
                        self.show_toast.run((message, true));
                    }
                }
            }
        });
    }
}

fn is_gone_prompt_error(err: &api::ClientApiError) -> bool {
    matches!(
        err,
        api::ClientApiError::Server {
            code: Some(code),
            ..
        } if code == "git_prompt_not_found" || code == "git_prompt_already_resolved"
    )
}

pub fn setup_git_prompts_loader(
    git_prompts_rev: ReadSignal<u64>,
    ctx: GitPromptCtx,
    access: AccessCtx,
) {
    let req_seq = RwSignal::new(0_u64);
    let loader = Effect::new(move |_| {
        git_prompts_rev.track();
        if !access.is_loaded() {
            return;
        }
        let seq = req_seq.get_untracked().wrapping_add(1);
        req_seq.set(seq);
        spawn_local(async move {
            let fetched = api::fetch_git_prompts().await;
            if req_seq.try_get_untracked() != Some(seq) {
                return;
            }
            match fetched {
                Ok(response) => ctx.apply_prompts(response.prompts),
                Err(err) => {
                    leptos::logging::warn!("could not load pending Git prompts: {err}");
                }
            }
        });
    });
    on_cleanup(move || loader.stop());
}

#[must_use]
pub(crate) fn prompt_heading(kind: &GitPromptKind, prompt: &str) -> &'static str {
    match kind {
        GitPromptKind::HostKeyConfirm { .. } => "Verify SSH host key",
        GitPromptKind::Confirm => "Confirm Git prompt",
        GitPromptKind::Notice => "Confirm security key",
        GitPromptKind::Secret => {
            if is_passphrase_prompt(prompt) {
                "SSH key passphrase"
            } else {
                "Git authentication"
            }
        }
        GitPromptKind::Text | GitPromptKind::Unknown => "Git authentication",
    }
}

#[must_use]
pub(crate) fn prompt_submit_label(kind: &GitPromptKind) -> &'static str {
    match kind {
        GitPromptKind::HostKeyConfirm { .. } => "Trust host & continue",
        GitPromptKind::Confirm
        | GitPromptKind::Notice
        | GitPromptKind::Secret
        | GitPromptKind::Text
        | GitPromptKind::Unknown => "Continue",
    }
}

#[must_use]
pub(crate) fn operation_summary(operation: GitPromptOperationWire, target: Option<&str>) -> String {
    let op = match operation {
        GitPromptOperationWire::Clone => "Git clone",
        GitPromptOperationWire::Fetch => "Git fetch",
        GitPromptOperationWire::Pull => "Git pull",
        GitPromptOperationWire::Push => "Git push",
        GitPromptOperationWire::Unknown => "Git operation",
    };
    match target.map(str::trim).filter(|value| !value.is_empty()) {
        Some(target_text) => format!("{op} · {target_text}"),
        None => op.to_owned(),
    }
}

#[must_use]
pub(crate) fn can_submit_prompt(kind: &GitPromptKind, input: &str) -> bool {
    match kind {
        GitPromptKind::HostKeyConfirm { .. } | GitPromptKind::Confirm => true,
        GitPromptKind::Notice => false,
        GitPromptKind::Secret | GitPromptKind::Text | GitPromptKind::Unknown => !input.is_empty(),
    }
}

#[must_use]
pub(crate) fn is_passphrase_prompt(prompt: &str) -> bool {
    prompt.to_ascii_lowercase().contains("passphrase")
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{GitPromptKind, GitPromptOperationWire};

    use super::{
        PromptFormState, can_submit_prompt, is_passphrase_prompt, operation_summary,
        prompt_heading, prompt_submit_label,
    };

    #[test]
    fn prompt_headings_and_submit_labels_match_kind() {
        let host_key = GitPromptKind::HostKeyConfirm {
            host: Some(String::from("github.com")),
            key_type: Some(String::from("ED25519")),
            fingerprint: Some(String::from("SHA256:abc")),
        };
        assert_eq!(prompt_heading(&host_key, ""), "Verify SSH host key");
        assert_eq!(prompt_submit_label(&host_key), "Trust host & continue");

        assert_eq!(
            prompt_heading(
                &GitPromptKind::Secret,
                "Enter passphrase for key '/root/.ssh/id_ed25519':"
            ),
            "SSH key passphrase"
        );
        assert_eq!(
            prompt_heading(&GitPromptKind::Secret, "Password for 'https://github.com':"),
            "Git authentication"
        );
        assert_eq!(prompt_submit_label(&GitPromptKind::Secret), "Continue");
        assert_eq!(
            prompt_heading(&GitPromptKind::Confirm, "Continue?"),
            "Confirm Git prompt"
        );
    }

    #[test]
    fn operation_summary_formats_with_and_without_target() {
        assert_eq!(
            operation_summary(
                GitPromptOperationWire::Clone,
                Some("git@github.com:org/repo.git")
            ),
            "Git clone · git@github.com:org/repo.git"
        );
        assert_eq!(
            operation_summary(GitPromptOperationWire::Fetch, None),
            "Git fetch"
        );
        assert_eq!(
            operation_summary(GitPromptOperationWire::Pull, Some("  ")),
            "Git pull"
        );
        assert_eq!(
            operation_summary(GitPromptOperationWire::Push, None),
            "Git push"
        );
    }

    #[test]
    fn form_state_resets_secret_and_visibility_on_prompt_switch() {
        let mut form = PromptFormState::default();
        form.sync_for_active(Some("p1"));
        form.input = String::from("top-secret");
        form.toggle_secret_visibility();
        form.error = Some(String::from("bad"));
        assert!(form.reveal_secret);

        form.sync_for_active(Some("p1"));
        assert_eq!(form.input, "top-secret");
        assert!(form.reveal_secret);

        form.sync_for_active(Some("p2"));
        assert!(form.input.is_empty());
        assert!(!form.reveal_secret);
        assert!(form.error.is_none());
    }

    #[test]
    fn can_submit_prompt_enforces_non_empty_for_inputs_only() {
        assert!(can_submit_prompt(
            &GitPromptKind::HostKeyConfirm {
                host: None,
                key_type: None,
                fingerprint: None,
            },
            ""
        ));
        assert!(can_submit_prompt(&GitPromptKind::Confirm, ""));
        assert!(!can_submit_prompt(&GitPromptKind::Secret, ""));
        assert!(can_submit_prompt(&GitPromptKind::Secret, "pass"));
        assert!(!can_submit_prompt(&GitPromptKind::Text, ""));
        assert!(can_submit_prompt(&GitPromptKind::Text, "octocat"));
        assert!(is_passphrase_prompt("Enter PASSPHRASE for key"));
        assert!(!is_passphrase_prompt("Password for host"));
    }
}
