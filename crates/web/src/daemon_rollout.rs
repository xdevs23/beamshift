// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{DaemonRolloutStatusDto, DaemonRolloutWarningWire, short_component_hash};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::access::{AccessCtx, ResolvedAccess};
use crate::api;
use crate::dom_events::update_rim_pointer;
use crate::icons::{IconAlertCircle, IconClose};
use crate::styles::RimTone;

#[derive(Debug, Clone, PartialEq, Eq)]
struct RolloutWarningCopy {
    title: &'static str,
    summary: String,
    hint: &'static str,
    version_detail: Option<String>,
}

fn format_version_detail(running_hash: Option<&str>, target_hash: Option<&str>) -> Option<String> {
    match (running_hash, target_hash) {
        (Some(running), Some(target)) => Some(format!(
            "{} -> {}",
            short_component_hash(running),
            short_component_hash(target),
        )),
        (None, Some(target)) => Some(format!("target {}", short_component_hash(target))),
        (Some(running), None) => Some(short_component_hash(running).to_owned()),
        (None, None) => None,
    }
}

fn format_warning_copy(warning: &DaemonRolloutWarningWire) -> RolloutWarningCopy {
    match warning {
        DaemonRolloutWarningWire::Deferred {
            active_sessions,
            running_hash,
            target_hash,
        } => {
            let summary = if *active_sessions == 1 {
                String::from(
                    "An outdated terminal daemon is kept alive by 1 open terminal tab or VM.",
                )
            } else {
                format!(
                    "An outdated terminal daemon is kept alive by {active_sessions} open terminal tabs or VMs."
                )
            };
            RolloutWarningCopy {
                title: "Terminal daemon update pending",
                summary,
                hint: "Close open terminal tabs and VMs so the daemon can restart before launching a new VM.",
                version_detail: format_version_detail(
                    running_hash.as_deref(),
                    target_hash.as_deref(),
                ),
            }
        }
        DaemonRolloutWarningWire::Unsupported {
            running_hash,
            target_hash,
        } => RolloutWarningCopy {
            title: "Terminal daemon update required",
            summary: String::from(
                "The running terminal daemon is outdated and cannot be replaced automatically.",
            ),
            hint: "Restart the terminal daemon before launching a new VM.",
            version_detail: format_version_detail(running_hash.as_deref(), target_hash.as_deref()),
        },
        DaemonRolloutWarningWire::BackedOff {
            attempts,
            exhausted,
            running_hash,
            target_hash,
        } => {
            let summary = if *exhausted {
                if *attempts == 1 {
                    String::from("The terminal daemon did not update after 1 attempt.")
                } else {
                    format!("The terminal daemon did not update after {attempts} attempts.")
                }
            } else if *attempts == 1 {
                String::from("Retrying terminal daemon update after 1 failed attempt.")
            } else {
                format!("Retrying terminal daemon update after {attempts} failed attempts.")
            };
            RolloutWarningCopy {
                title: "Terminal daemon update failed",
                summary,
                hint: "Check the server and daemon logs, or restart the terminal daemon before launching a new VM.",
                version_detail: format_version_detail(
                    running_hash.as_deref(),
                    target_hash.as_deref(),
                ),
            }
        }
        DaemonRolloutWarningWire::Unknown => RolloutWarningCopy {
            title: "Terminal daemon update required",
            summary: String::from("The running terminal daemon needs an update."),
            hint: "Restart the terminal daemon.",
            version_detail: None,
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DaemonRolloutDismissKey {
    Deferred {
        running_hash: Option<String>,
        target_hash: Option<String>,
    },
    Unsupported {
        running_hash: Option<String>,
        target_hash: Option<String>,
    },
    BackedOff {
        exhausted: bool,
        running_hash: Option<String>,
        target_hash: Option<String>,
    },
    Unknown,
}

impl DaemonRolloutDismissKey {
    fn from_warning(warning: &DaemonRolloutWarningWire) -> Self {
        match warning {
            DaemonRolloutWarningWire::Deferred {
                running_hash,
                target_hash,
                ..
            } => Self::Deferred {
                running_hash: running_hash.clone(),
                target_hash: target_hash.clone(),
            },
            DaemonRolloutWarningWire::Unsupported {
                running_hash,
                target_hash,
            } => Self::Unsupported {
                running_hash: running_hash.clone(),
                target_hash: target_hash.clone(),
            },
            DaemonRolloutWarningWire::BackedOff {
                exhausted,
                running_hash,
                target_hash,
                ..
            } => Self::BackedOff {
                exhausted: *exhausted,
                running_hash: running_hash.clone(),
                target_hash: target_hash.clone(),
            },
            DaemonRolloutWarningWire::Unknown => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DaemonRolloutBannerState {
    status: Option<DaemonRolloutStatusDto>,
    dismissed: Option<DaemonRolloutDismissKey>,
}

impl DaemonRolloutBannerState {
    pub fn apply_status(&mut self, next: DaemonRolloutStatusDto) {
        if next.warning.is_none() {
            self.dismissed = None;
        }
        self.status = Some(next);
    }

    pub fn clear(&mut self) {
        self.status = None;
        self.dismissed = None;
    }

    pub fn dismiss_current(&mut self) {
        self.dismissed = self
            .status
            .as_ref()
            .and_then(|status| status.warning.as_ref())
            .map(DaemonRolloutDismissKey::from_warning);
    }

    #[must_use]
    pub fn visible_warning(&self) -> Option<&DaemonRolloutWarningWire> {
        let warning = self.status.as_ref()?.warning.as_ref()?;
        let key = DaemonRolloutDismissKey::from_warning(warning);
        (self.dismissed.as_ref() != Some(&key)).then_some(warning)
    }
}

#[derive(Clone, Copy)]
pub struct DaemonRolloutCtx {
    state: RwSignal<DaemonRolloutBannerState>,
}

impl Default for DaemonRolloutCtx {
    fn default() -> Self {
        Self::new()
    }
}

impl DaemonRolloutCtx {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: RwSignal::new(DaemonRolloutBannerState::default()),
        }
    }

    fn apply_status(self, next: DaemonRolloutStatusDto) {
        if !self.state.is_disposed() {
            self.state.update(|state| state.apply_status(next));
        }
    }

    fn clear(self) {
        if !self.state.is_disposed() {
            self.state.update(DaemonRolloutBannerState::clear);
        }
    }

    fn dismiss_current(self) {
        if !self.state.is_disposed() {
            self.state.update(DaemonRolloutBannerState::dismiss_current);
        }
    }

    #[must_use]
    fn visible_warning(self) -> Option<DaemonRolloutWarningWire> {
        self.state.with(|state| state.visible_warning().cloned())
    }
}

pub fn setup_daemon_rollout_loader(
    daemon_rollout_rev: ReadSignal<u64>,
    ctx: DaemonRolloutCtx,
    access: AccessCtx,
) {
    let loader = Effect::new(move |_| {
        let can_read = access.can_host_network_read();
        let requested_rev = daemon_rollout_rev.get();
        if !can_read {
            ctx.clear();
            return;
        }
        spawn_local(async move {
            let fetched = api::fetch_daemon_rollout().await;
            let still_allowed = access
                .with_resolved_untracked(ResolvedAccess::can_host_network_read)
                .unwrap_or(false);
            if !still_allowed || daemon_rollout_rev.try_get_untracked() != Some(requested_rev) {
                return;
            }
            match fetched {
                Ok(status) => ctx.apply_status(status),
                Err(err) => leptos::logging::warn!("could not load daemon rollout status: {err}"),
            }
        });
    });
    on_cleanup(move || loader.stop());
}

#[component]
pub fn DaemonRolloutBannerCard(ctx: DaemonRolloutCtx) -> impl IntoView {
    let access = use_context::<AccessCtx>();

    view! {
        {move || {
            if !access.is_some_and(AccessCtx::can_host_network_read) {
                return None;
            }
            let warning = ctx.visible_warning()?;
            let copy = format_warning_copy(&warning);
            let version_detail = copy.version_detail;
            Some(view! {
                <div
                    class="bs-rim-left backdrop-blur-2xl w-[min(460px,100%)] px-3.5 py-2.5 flex items-start gap-2.5 text-[12.5px] leading-[1.45] text-text shadow-[0_20px_50px_-18px_var(--shade)] pointer-events-auto"
                    data-tone=RimTone::Warn.as_data_tone()
                    role="status"
                    aria-live="polite"
                    on:pointermove=move |event| update_rim_pointer(&event)
                >
                    <IconAlertCircle class="mt-[1px] text-warn" />
                    <div class="flex-1 min-w-0 flex flex-col gap-0.5">
                        <div class="flex flex-wrap items-baseline gap-x-2 gap-y-0.5">
                            <span class="font-display text-[13px] font-semibold text-text-strong">
                                {copy.title}
                            </span>
                            {version_detail.map(|detail| view! {
                                <span class="font-mono tabular-nums text-[11.5px] text-text-muted break-all">
                                    {detail}
                                </span>
                            })}
                        </div>
                        <p class="text-text break-words">{copy.summary}</p>
                        <p class="text-[12px] text-text-muted break-words">{copy.hint}</p>
                    </div>
                    <button
                        type="button"
                        class="w-7 h-7 max-md:w-11 max-md:h-11 [@media(pointer:coarse)]:w-11 [@media(pointer:coarse)]:h-11 grid place-items-center rounded-[7px] flex-none text-text-muted hover:bg-hover hover:text-text-strong transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                        aria-label="Dismiss terminal daemon warning"
                        on:click=move |_| ctx.dismiss_current()
                    >
                        <IconClose />
                    </button>
                </div>
            })
        }}
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{DaemonRolloutStatusDto, DaemonRolloutWarningWire};

    use super::{DaemonRolloutBannerState, format_warning_copy};

    #[test]
    fn banner_stays_hidden_when_unloaded_or_up_to_date() {
        let mut state = DaemonRolloutBannerState::default();
        assert_eq!(state.visible_warning(), None);

        state.apply_status(DaemonRolloutStatusDto { warning: None });
        assert_eq!(state.visible_warning(), None);
    }

    #[test]
    fn banner_dismisses_current_warning_reappears_on_change_and_resets_after_clear() {
        let mut state = DaemonRolloutBannerState::default();
        let deferred_two = DaemonRolloutWarningWire::Deferred {
            active_sessions: 2,
            running_hash: Some(String::from("1111222233334444")),
            target_hash: Some(String::from("aaaa555566667777")),
        };
        state.apply_status(DaemonRolloutStatusDto {
            warning: Some(deferred_two.clone()),
        });
        assert_eq!(state.visible_warning(), Some(&deferred_two));

        state.dismiss_current();
        assert_eq!(state.visible_warning(), None);

        state.apply_status(DaemonRolloutStatusDto {
            warning: Some(deferred_two.clone()),
        });
        assert_eq!(state.visible_warning(), None);

        let deferred_one = DaemonRolloutWarningWire::Deferred {
            active_sessions: 1,
            running_hash: Some(String::from("1111222233334444")),
            target_hash: Some(String::from("aaaa555566667777")),
        };
        state.apply_status(DaemonRolloutStatusDto {
            warning: Some(deferred_one.clone()),
        });
        assert_eq!(state.visible_warning(), None);

        let backed_off = DaemonRolloutWarningWire::BackedOff {
            attempts: 1,
            exhausted: false,
            running_hash: Some(String::from("1111222233334444")),
            target_hash: Some(String::from("aaaa555566667777")),
        };
        state.apply_status(DaemonRolloutStatusDto {
            warning: Some(backed_off.clone()),
        });
        assert_eq!(state.visible_warning(), Some(&backed_off));

        state.dismiss_current();
        assert_eq!(state.visible_warning(), None);

        state.apply_status(DaemonRolloutStatusDto { warning: None });
        assert_eq!(state.visible_warning(), None);

        state.apply_status(DaemonRolloutStatusDto {
            warning: Some(deferred_one.clone()),
        });
        assert_eq!(state.visible_warning(), Some(&deferred_one));

        state.dismiss_current();
        state.clear();
        assert_eq!(state.visible_warning(), None);
        state.apply_status(DaemonRolloutStatusDto {
            warning: Some(deferred_one.clone()),
        });
        assert_eq!(state.visible_warning(), Some(&deferred_one));
    }

    #[test]
    fn copy_formats_all_warning_states_cleanly() {
        let cases = [
            DaemonRolloutWarningWire::Deferred {
                active_sessions: 1,
                running_hash: Some(String::from("oldhash12345")),
                target_hash: Some(String::from("newhash67890")),
            },
            DaemonRolloutWarningWire::Deferred {
                active_sessions: 3,
                running_hash: Some(String::from("legacy")),
                target_hash: Some(String::from("newhash67890")),
            },
            DaemonRolloutWarningWire::Unsupported {
                running_hash: Some(String::from("oldhash12345")),
                target_hash: Some(String::from("newhash67890")),
            },
            DaemonRolloutWarningWire::BackedOff {
                attempts: 1,
                exhausted: false,
                running_hash: None,
                target_hash: Some(String::from("newhash67890")),
            },
            DaemonRolloutWarningWire::BackedOff {
                attempts: 3,
                exhausted: true,
                running_hash: Some(String::from("oldhash12345")),
                target_hash: Some(String::from("newhash67890")),
            },
            DaemonRolloutWarningWire::Unknown,
        ];

        for warning in &cases {
            let copy = format_warning_copy(warning);
            assert!(!copy.title.contains('\u{2014}'));
            assert!(!copy.title.contains(';'));
            assert!(!copy.summary.contains('\u{2014}'));
            assert!(!copy.summary.contains(';'));
            assert!(!copy.hint.contains('\u{2014}'));
            assert!(!copy.hint.contains(';'));
            assert!(!copy.title.contains("Beamshift"));
            assert!(!copy.summary.contains("Beamshift"));
            assert!(!copy.hint.contains("Beamshift"));
        }

        let singular = format_warning_copy(&cases[0]);
        assert!(singular.summary.contains("1 open terminal tab or VM"));
        assert_eq!(
            singular.version_detail.as_deref(),
            Some("oldhash1 -> newhash6")
        );

        let plural = format_warning_copy(&cases[1]);
        assert!(plural.summary.contains("3 open terminal tabs or VMs"));
        assert_eq!(plural.version_detail.as_deref(), Some("legacy -> newhash6"));
    }
}
