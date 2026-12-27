// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::VmCatalogResponse;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::access::AccessCtx;
use crate::api;
use crate::shell::PopoverKind;
use crate::url_state::{Stage, UrlState};

#[derive(Clone, Copy)]
pub struct VmCatalogLoaderDeps {
    pub access: AccessCtx,
    pub tabs_rev: ReadSignal<u64>,
    pub url_state: ReadSignal<UrlState>,
    pub open_popover: ReadSignal<PopoverKind>,
    pub set_all_vms: WriteSignal<Option<VmCatalogResponse>>,
    pub vms_fresh: RwSignal<bool>,
    pub set_vm_loading: WriteSignal<bool>,
    pub show_toast: Callback<(String, bool)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VmListView {
    Dashboard,
    Sessions,
    Supervision,
}

impl VmListView {
    const fn from_url(state: &UrlState) -> Option<Self> {
        if state.is_dashboard() {
            return Some(Self::Dashboard);
        }
        match state.stage() {
            Stage::Sessions => Some(Self::Sessions),
            Stage::Supervision => Some(Self::Supervision),
            Stage::Manager | Stage::Board => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VmCatalogDemand {
    can_read: bool,
    view: Option<VmListView>,
    popover_open: bool,
    tabs_rev: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VmCatalogStep {
    Clear,
    Keep,
    MarkStale,
    Refresh { report_errors: bool },
}

impl VmCatalogDemand {
    fn step_from(self, previous: Option<Self>) -> VmCatalogStep {
        if !self.can_read {
            return VmCatalogStep::Clear;
        }
        let popover_opened =
            self.popover_open && previous.is_some_and(|earlier| !earlier.popover_open);
        let access_gained = previous.is_none_or(|earlier| !earlier.can_read);
        let view_entered =
            self.view.is_some() && previous.is_none_or(|earlier| earlier.view != self.view);
        let tabs_changed = previous.is_some_and(|earlier| earlier.tabs_rev != self.tabs_rev);
        let lists_vms = self.view.is_some() || self.popover_open;
        if !lists_vms {
            return if tabs_changed {
                VmCatalogStep::MarkStale
            } else {
                VmCatalogStep::Keep
            };
        }
        if popover_opened || access_gained || view_entered || tabs_changed {
            VmCatalogStep::Refresh {
                report_errors: popover_opened,
            }
        } else {
            VmCatalogStep::Keep
        }
    }
}

pub fn setup_vm_catalog_loader(deps: VmCatalogLoaderDeps) {
    let latest_request = StoredValue::new(0_u64);
    let view = Memo::new(move |_| deps.url_state.with(VmListView::from_url));
    let popover_open = Memo::new(move |_| {
        matches!(
            deps.open_popover.get(),
            PopoverKind::Projects | PopoverKind::NewTab
        )
    });
    let loader = Effect::new(move |previous: Option<VmCatalogDemand>| {
        let demand = VmCatalogDemand {
            can_read: deps.access.is_loaded() && deps.access.can_read_vms(),
            view: view.get(),
            popover_open: popover_open.get(),
            tabs_rev: deps.tabs_rev.get(),
        };
        match demand.step_from(previous) {
            VmCatalogStep::Clear => {
                skip_pending_response(latest_request);
                deps.set_all_vms.set(None);
                deps.vms_fresh.set(false);
                deps.set_vm_loading.set(false);
            }
            VmCatalogStep::Keep => {}
            VmCatalogStep::MarkStale => {
                skip_pending_response(latest_request);
                deps.vms_fresh.set(false);
                deps.set_vm_loading.set(false);
            }
            VmCatalogStep::Refresh { report_errors } => {
                load_vm_catalog(deps, latest_request, report_errors);
            }
        }
        demand
    });
    on_cleanup(move || loader.stop());
}

fn skip_pending_response(latest_request: StoredValue<u64>) {
    latest_request.update_value(|request| *request = request.wrapping_add(1));
}

fn load_vm_catalog(
    deps: VmCatalogLoaderDeps,
    latest_request: StoredValue<u64>,
    report_errors: bool,
) {
    skip_pending_response(latest_request);
    let request = latest_request.get_value();
    deps.set_vm_loading.set(true);
    spawn_local(async move {
        let fetched = api::fetch_vms(None).await;
        if latest_request.try_get_value() != Some(request) {
            return;
        }
        deps.set_vm_loading.set(false);
        match fetched {
            Ok(catalog) => {
                deps.set_all_vms.set(Some(catalog));
                deps.vms_fresh.set(true);
            }
            Err(err) => {
                deps.vms_fresh.set(false);
                if report_errors {
                    deps.show_toast.run((err.to_string(), true));
                } else {
                    leptos::logging::warn!("could not refresh running VMs: {err}");
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{VmCatalogDemand, VmCatalogStep, VmListView};

    const HIDDEN: VmCatalogDemand = VmCatalogDemand {
        can_read: true,
        view: None,
        popover_open: false,
        tabs_rev: 1,
    };
    const QUIET_REFRESH: VmCatalogStep = VmCatalogStep::Refresh {
        report_errors: false,
    };

    #[test]
    fn tab_changes_fetch_vms_only_while_a_view_lists_them() {
        assert_eq!(HIDDEN.step_from(None), VmCatalogStep::Keep);
        let hidden_change = VmCatalogDemand {
            tabs_rev: 2,
            ..HIDDEN
        };
        assert_eq!(
            hidden_change.step_from(Some(HIDDEN)),
            VmCatalogStep::MarkStale
        );

        let sessions = VmCatalogDemand {
            view: Some(VmListView::Sessions),
            ..hidden_change
        };
        assert_eq!(sessions.step_from(Some(hidden_change)), QUIET_REFRESH);
        assert_eq!(sessions.step_from(Some(sessions)), VmCatalogStep::Keep);
        let sessions_change = VmCatalogDemand {
            tabs_rev: 3,
            ..sessions
        };
        assert_eq!(sessions_change.step_from(Some(sessions)), QUIET_REFRESH);
        assert_eq!(HIDDEN.step_from(Some(HIDDEN)), VmCatalogStep::Keep);
    }

    #[test]
    fn opening_a_vm_popover_refreshes_once_and_reports_errors() {
        let open = VmCatalogDemand {
            popover_open: true,
            ..HIDDEN
        };
        assert_eq!(
            open.step_from(Some(HIDDEN)),
            VmCatalogStep::Refresh {
                report_errors: true
            }
        );
        assert_eq!(open.step_from(Some(open)), VmCatalogStep::Keep);
        assert_eq!(HIDDEN.step_from(Some(open)), VmCatalogStep::Keep);
    }

    #[test]
    fn catalog_is_loaded_when_access_arrives_and_cleared_when_it_is_revoked() {
        let sessions = VmCatalogDemand {
            view: Some(VmListView::Sessions),
            ..HIDDEN
        };
        let denied = VmCatalogDemand {
            can_read: false,
            ..sessions
        };
        assert_eq!(denied.step_from(None), VmCatalogStep::Clear);
        assert_eq!(sessions.step_from(Some(denied)), QUIET_REFRESH);
        assert_eq!(denied.step_from(Some(sessions)), VmCatalogStep::Clear);
    }
}
