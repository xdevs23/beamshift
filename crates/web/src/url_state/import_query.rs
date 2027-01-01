// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

use beamshift_contracts::HarnessId;

use super::super::UrlImportOverlay;
use super::{decode_query_component, encode_query_value};
use crate::chat_role::ImportTargetKind;

pub(super) fn encode_import(import: &UrlImportOverlay, params: &mut Vec<(&'static str, String)>) {
    params.push(("import", String::from("1")));
    if import.target == ImportTargetKind::Manager {
        params.push(("import_target", String::from("manager")));
    }
    if let Some(harness) = import.harness_filter.as_ref() {
        params.push(("import_h", encode_query_value(harness.as_str())));
    }
    if !import.search_query.is_empty() {
        params.push(("import_q", encode_query_value(&import.search_query)));
    }
}

pub(super) fn parse_import(params: &BTreeMap<&str, &str>) -> Option<UrlImportOverlay> {
    let open = params
        .get("import")
        .is_some_and(|v| matches!(*v, "1" | "true" | ""));
    if !open {
        return None;
    }
    let target = params
        .get("import_target")
        .and_then(|v| ImportTargetKind::from_query_value(&decode_query_component(v)))
        .unwrap_or_default();
    let harness_filter = params
        .get("import_h")
        .and_then(|v| HarnessId::parse(&decode_query_component(v)).ok());
    let search_query = params
        .get("import_q")
        .map(|v| decode_query_component(v))
        .unwrap_or_default();
    Some(UrlImportOverlay {
        target,
        harness_filter,
        search_query,
    })
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{HarnessId, InvalidHarnessId};

    use crate::chat_role::ImportTargetKind;
    use crate::url_state::{UrlImportOverlay, UrlState};

    #[test]
    fn import_overlay_round_trips_manager_and_coding_targets_in_url() -> Result<(), InvalidHarnessId>
    {
        let mut manager = UrlState::parse_url("/p/proj-1/chat/12");
        manager.overlays.import = Some(UrlImportOverlay {
            target: ImportTargetKind::Manager,
            harness_filter: Some(HarnessId::parse("cc")?),
            search_query: String::from("plan release"),
        });
        let encoded = manager.to_url();
        assert!(encoded.contains("import=1"));
        assert!(encoded.contains("import_target=manager"));
        assert_eq!(UrlState::parse_url(&encoded), manager);

        let coding = UrlState::parse_url("/p/proj-1/sessions/chat/7?import=1");
        assert_eq!(
            coding.overlays.import,
            Some(UrlImportOverlay {
                target: ImportTargetKind::Coding,
                harness_filter: None,
                search_query: String::new(),
            })
        );
        assert!(!coding.to_url().contains("import_target="));
        Ok(())
    }
}
