// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    HostTlsStatusDto, TailscaleTlsIssueDto, TailscaleTlsIssueKindWire, TailscaleTlsServingModeWire,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::access::{AccessCtx, ResolvedAccess};
use crate::api;
use crate::dom_events::update_rim_pointer;
use crate::icons::{IconAlertCircle, IconClose};
use crate::sidepane::SidepaneCtx;
use crate::styles::RimTone;

#[derive(Debug, Clone, PartialEq, Eq)]
struct IssueCopy {
    title: &'static str,
    summary: String,
    hint: &'static str,
}

fn format_issue_copy(issue: &TailscaleTlsIssueDto) -> IssueCopy {
    let (title, serving_note) = match issue.serving {
        TailscaleTlsServingModeWire::ExistingCertificate => (
            "Tailscale TLS renewal issue",
            "Continuing to serve the existing valid Tailscale certificate.",
        ),
        TailscaleTlsServingModeWire::FallbackSelfSigned => (
            "Tailscale TLS fallback",
            "Falling back to the self-signed certificate.",
        ),
        TailscaleTlsServingModeWire::Unknown => {
            ("Tailscale TLS issue", "Check the server TLS configuration.")
        }
    };

    let (summary, hint) = match issue.kind {
        TailscaleTlsIssueKindWire::SocketUnavailable => (
            match issue.socket_path.as_deref() {
                Some(path) => {
                    format!("Could not reach the tailscaled socket at {path}. {serving_note}")
                }
                None => format!("Could not reach tailscaled. {serving_note}"),
            },
            "Ensure tailscaled is running and its LocalAPI socket is reachable, or configure --tailscale-socket / BEAMSHIFT_TAILSCALE_SOCKET.",
        ),
        TailscaleTlsIssueKindWire::SocketPermissionDenied => (
            match issue.socket_path.as_deref() {
                Some(path) => format!(
                    "Permission denied connecting to the tailscaled socket at {path}. {serving_note}"
                ),
                None => {
                    format!("Permission denied connecting to the tailscaled socket. {serving_note}")
                }
            },
            "Check Unix socket permissions or group membership so the server user can access the tailscaled socket.",
        ),
        TailscaleTlsIssueKindWire::DaemonNotRunning => (
            format!("tailscaled is not connected to the tailnet. {serving_note}"),
            "Start or log in to tailscaled on the host so HTTPS certificates can be managed.",
        ),
        TailscaleTlsIssueKindWire::StatusUnavailable => (
            format!("Could not read node status from tailscaled. {serving_note}"),
            "Check tailscaled status and server logs for LocalAPI errors.",
        ),
        TailscaleTlsIssueKindWire::CertPermissionDenied => (
            format!("Tailscale denied certificate access for this host. {serving_note}"),
            "Allow the server user to fetch certificates by setting TS_PERMIT_CERT_UID=<user> in tailscaled (on NixOS: services.tailscale.permitCertUid = \"<user>\";).",
        ),
        TailscaleTlsIssueKindWire::HttpsDisabled => (
            format!("Tailscale HTTPS certificates are not enabled for this node. {serving_note}"),
            "Enable HTTPS Certificates in the Tailscale admin console DNS settings, then reload.",
        ),
        TailscaleTlsIssueKindWire::ProvisioningTimedOut => (
            format!("Timed out waiting for tailscaled to issue a certificate. {serving_note}"),
            "Check tailscaled logs for ACME validation progress and verify outbound internet connectivity.",
        ),
        TailscaleTlsIssueKindWire::ProvisioningFailed => (
            format!("Failed to obtain a valid Tailscale certificate. {serving_note}"),
            "Check tailscaled logs for ACME certificate issuance errors and verify outbound internet connectivity.",
        ),
        TailscaleTlsIssueKindWire::Unknown => (
            format!("Tailscale TLS reported an unrecognized issue. {serving_note}"),
            "Check server and tailscaled logs for details.",
        ),
    };

    IssueCopy {
        title,
        summary,
        hint,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostTlsBannerState {
    status: Option<HostTlsStatusDto>,
    dismissed: Option<TailscaleTlsIssueDto>,
}

impl HostTlsBannerState {
    pub fn apply_status(&mut self, next: HostTlsStatusDto) {
        if next.tailscale_issue.is_none() {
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
            .and_then(|status| status.tailscale_issue.clone());
    }

    #[must_use]
    pub fn visible_issue(&self) -> Option<&TailscaleTlsIssueDto> {
        let issue = self.status.as_ref()?.tailscale_issue.as_ref()?;
        (self.dismissed.as_ref() != Some(issue)).then_some(issue)
    }
}

#[derive(Clone, Copy)]
pub struct HostTlsCtx {
    state: RwSignal<HostTlsBannerState>,
}

impl Default for HostTlsCtx {
    fn default() -> Self {
        Self::new()
    }
}

impl HostTlsCtx {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: RwSignal::new(HostTlsBannerState::default()),
        }
    }

    fn apply_status(self, next: HostTlsStatusDto) {
        if !self.state.is_disposed() {
            self.state.update(|state| state.apply_status(next));
        }
    }

    fn clear(self) {
        if !self.state.is_disposed() {
            self.state.update(HostTlsBannerState::clear);
        }
    }

    fn dismiss_current(self) {
        if !self.state.is_disposed() {
            self.state.update(HostTlsBannerState::dismiss_current);
        }
    }

    #[must_use]
    fn visible_issue(self) -> Option<TailscaleTlsIssueDto> {
        self.state.with(|state| state.visible_issue().cloned())
    }
}

pub fn setup_host_tls_loader(host_tls_rev: ReadSignal<u64>, ctx: HostTlsCtx, access: AccessCtx) {
    let loader = Effect::new(move |_| {
        let can_read = access.can_host_network_read();
        let requested_rev = host_tls_rev.get();
        if !can_read {
            ctx.clear();
            return;
        }
        spawn_local(async move {
            let fetched = api::fetch_host_tls().await;
            if host_tls_rev.try_get_untracked() != Some(requested_rev) {
                return;
            }
            if !access
                .with_resolved_untracked(ResolvedAccess::can_host_network_read)
                .unwrap_or(false)
            {
                return;
            }
            match fetched {
                Ok(status) => ctx.apply_status(status),
                Err(err) => leptos::logging::warn!("could not load host TLS status: {err}"),
            }
        });
    });
    on_cleanup(move || loader.stop());
}

#[component]
pub fn HostTlsBanner(ctx: HostTlsCtx, sidepane: SidepaneCtx) -> impl IntoView {
    let access = use_context::<AccessCtx>();

    view! {
        {move || {
            if !access.is_some_and(AccessCtx::can_host_network_read) {
                return None;
            }
            let issue = ctx.visible_issue()?;
            let copy = format_issue_copy(&issue);
            let domain = issue.domain;
            let banner_cls = move || {
                if sidepane.is_open() {
                    "fixed left-4 @max-top-islands:left-3 max-md:right-4 max-md:@max-top-islands:right-3 md:right-[calc(var(--sidepane-w)+var(--sidepane-gap)*2)] top-[72px] @max-top-islands:top-[calc(var(--mobile-top-bar-h)+10px)] z-[35] flex justify-end @max-top-islands:justify-center pointer-events-none motion-safe:transition-[right] motion-safe:duration-200 motion-safe:ease-[cubic-bezier(0.2,0.8,0.2,1)]"
                } else {
                    "fixed left-4 right-4 @max-top-islands:left-3 @max-top-islands:right-3 top-[72px] @max-top-islands:top-[calc(var(--mobile-top-bar-h)+10px)] z-[35] flex justify-end @max-top-islands:justify-center pointer-events-none motion-safe:transition-[right] motion-safe:duration-200 motion-safe:ease-[cubic-bezier(0.2,0.8,0.2,1)]"
                }
            };
            Some(view! {
                <div class=banner_cls>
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
                                {domain.map(|name| view! {
                                    <span class="font-mono text-[11.5px] text-text-muted break-all">
                                        {name}
                                    </span>
                                })}
                            </div>
                            <p class="text-text break-words">{copy.summary}</p>
                            <p class="text-[12px] text-text-muted break-words">{copy.hint}</p>
                        </div>
                        <button
                            type="button"
                            class="w-7 h-7 @max-top-islands:w-9 @max-top-islands:h-9 grid place-items-center rounded-[7px] flex-none text-text-muted hover:bg-hover hover:text-text-strong transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                            aria-label="Dismiss Tailscale TLS warning"
                            on:click=move |_| ctx.dismiss_current()
                        >
                            <IconClose />
                        </button>
                    </div>
                </div>
            })
        }}
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        HostTlsStatusDto, TailscaleTlsIssueDto, TailscaleTlsIssueKindWire,
        TailscaleTlsServingModeWire,
    };

    use super::{HostTlsBannerState, format_issue_copy};

    fn sample_issue(
        kind: TailscaleTlsIssueKindWire,
        domain: Option<&str>,
        serving: TailscaleTlsServingModeWire,
    ) -> TailscaleTlsIssueDto {
        TailscaleTlsIssueDto {
            kind,
            domain: domain.map(str::to_owned),
            socket_path: None,
            serving,
        }
    }

    #[test]
    fn banner_stays_hidden_when_unloaded_or_healthy() {
        let mut state = HostTlsBannerState::default();
        assert_eq!(state.visible_issue(), None);

        state.apply_status(HostTlsStatusDto {
            tls_enabled: true,
            tailscale_issue: None,
        });
        assert_eq!(state.visible_issue(), None);
    }

    #[test]
    fn banner_dismisses_current_issue_reappears_on_change_and_resets_after_clear() {
        let mut state = HostTlsBannerState::default();
        let first = sample_issue(
            TailscaleTlsIssueKindWire::CertPermissionDenied,
            Some("box.tailnet.ts.net"),
            TailscaleTlsServingModeWire::FallbackSelfSigned,
        );
        state.apply_status(HostTlsStatusDto {
            tls_enabled: true,
            tailscale_issue: Some(first.clone()),
        });
        assert_eq!(state.visible_issue(), Some(&first));

        state.dismiss_current();
        assert_eq!(state.visible_issue(), None);

        state.apply_status(HostTlsStatusDto {
            tls_enabled: true,
            tailscale_issue: Some(first.clone()),
        });
        assert_eq!(state.visible_issue(), None);

        let second = sample_issue(
            TailscaleTlsIssueKindWire::HttpsDisabled,
            None,
            TailscaleTlsServingModeWire::FallbackSelfSigned,
        );
        state.apply_status(HostTlsStatusDto {
            tls_enabled: true,
            tailscale_issue: Some(second.clone()),
        });
        assert_eq!(state.visible_issue(), Some(&second));

        state.dismiss_current();
        assert_eq!(state.visible_issue(), None);

        state.apply_status(HostTlsStatusDto {
            tls_enabled: true,
            tailscale_issue: None,
        });
        assert_eq!(state.visible_issue(), None);

        state.apply_status(HostTlsStatusDto {
            tls_enabled: true,
            tailscale_issue: Some(second.clone()),
        });
        assert_eq!(state.visible_issue(), Some(&second));
    }

    #[test]
    fn clearing_on_permission_loss_hides_banner_and_resets_dismissal() {
        let mut state = HostTlsBannerState::default();
        let issue = sample_issue(
            TailscaleTlsIssueKindWire::SocketUnavailable,
            None,
            TailscaleTlsServingModeWire::FallbackSelfSigned,
        );
        state.apply_status(HostTlsStatusDto {
            tls_enabled: true,
            tailscale_issue: Some(issue.clone()),
        });
        state.dismiss_current();
        assert_eq!(state.visible_issue(), None);

        state.clear();
        assert_eq!(state.visible_issue(), None);

        state.apply_status(HostTlsStatusDto {
            tls_enabled: true,
            tailscale_issue: Some(issue.clone()),
        });
        assert_eq!(state.visible_issue(), Some(&issue));
    }

    #[test]
    fn copy_distinguishes_existing_cert_renewal_failure_from_self_signed_fallback() {
        let renewal = sample_issue(
            TailscaleTlsIssueKindWire::ProvisioningFailed,
            Some("box.tailnet.ts.net"),
            TailscaleTlsServingModeWire::ExistingCertificate,
        );
        let renewal_copy = format_issue_copy(&renewal);
        assert_eq!(renewal_copy.title, "Tailscale TLS renewal issue");
        assert!(
            renewal_copy
                .summary
                .contains("Continuing to serve the existing valid Tailscale certificate.")
        );
        assert!(!renewal_copy.summary.contains("self-signed"));

        let fallback = sample_issue(
            TailscaleTlsIssueKindWire::CertPermissionDenied,
            Some("box.tailnet.ts.net"),
            TailscaleTlsServingModeWire::FallbackSelfSigned,
        );
        let fallback_copy = format_issue_copy(&fallback);
        assert_eq!(fallback_copy.title, "Tailscale TLS fallback");
        assert!(
            fallback_copy
                .summary
                .contains("Falling back to the self-signed certificate.")
        );
        assert!(fallback_copy.hint.contains("TS_PERMIT_CERT_UID"));
        assert!(
            fallback_copy
                .hint
                .contains("services.tailscale.permitCertUid")
        );
        assert!(!fallback_copy.summary.contains("box.tailnet.ts.net"));
        assert!(!renewal_copy.summary.contains("box.tailnet.ts.net"));
    }

    #[test]
    fn copy_separates_socket_from_cert_permissions_and_avoids_trademarks() {
        let socket_denied = TailscaleTlsIssueDto {
            kind: TailscaleTlsIssueKindWire::SocketPermissionDenied,
            domain: None,
            socket_path: Some(String::from("/var/run/tailscale/tailscaled.sock")),
            serving: TailscaleTlsServingModeWire::FallbackSelfSigned,
        };
        let socket_copy = format_issue_copy(&socket_denied);
        assert!(!socket_copy.hint.contains("TS_PERMIT_CERT_UID"));
        assert!(socket_copy.hint.contains("Unix socket permissions"));
        assert!(!socket_copy.hint.contains("Beamshift"));

        let daemon_stopped = sample_issue(
            TailscaleTlsIssueKindWire::DaemonNotRunning,
            None,
            TailscaleTlsServingModeWire::FallbackSelfSigned,
        );
        let daemon_copy = format_issue_copy(&daemon_stopped);
        assert!(daemon_copy.summary.contains("not connected"));

        let status_err = sample_issue(
            TailscaleTlsIssueKindWire::StatusUnavailable,
            None,
            TailscaleTlsServingModeWire::FallbackSelfSigned,
        );
        let status_copy = format_issue_copy(&status_err);
        assert!(status_copy.summary.contains("node status"));

        for kind in [
            TailscaleTlsIssueKindWire::SocketUnavailable,
            TailscaleTlsIssueKindWire::SocketPermissionDenied,
            TailscaleTlsIssueKindWire::DaemonNotRunning,
            TailscaleTlsIssueKindWire::StatusUnavailable,
            TailscaleTlsIssueKindWire::CertPermissionDenied,
            TailscaleTlsIssueKindWire::HttpsDisabled,
            TailscaleTlsIssueKindWire::ProvisioningTimedOut,
            TailscaleTlsIssueKindWire::ProvisioningFailed,
            TailscaleTlsIssueKindWire::Unknown,
        ] {
            let copy = format_issue_copy(&sample_issue(
                kind,
                Some("box.tailnet.ts.net"),
                TailscaleTlsServingModeWire::FallbackSelfSigned,
            ));
            assert!(!copy.summary.contains("Beamshift"));
            assert!(!copy.hint.contains("Beamshift"));
            assert!(!copy.hint.contains("Let's Encrypt"));
            assert!(!copy.summary.contains("box.tailnet.ts.net"));
        }
    }
}
