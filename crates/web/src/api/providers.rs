// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CreateProviderInstanceRequest, ProviderActionResponse, ProviderInstanceSummaryDto,
    ProvidersSettingsResponse, UpdateProviderInstanceRequest,
};

use super::{
    ClientApiError, RequestTimeout, encode_path_segment, get_json, receive_json,
    receive_json_within, send_json,
};

pub async fn list_providers() -> Result<ProvidersSettingsResponse, ClientApiError> {
    get_json("/api/settings/providers").await
}

pub async fn create_provider(
    payload: &CreateProviderInstanceRequest,
) -> Result<ProviderInstanceSummaryDto, ClientApiError> {
    receive_json("POST", "/api/settings/providers", payload).await
}

pub async fn update_provider(
    id: &str,
    payload: &UpdateProviderInstanceRequest,
) -> Result<ProviderInstanceSummaryDto, ClientApiError> {
    let encoded = encode_path_segment(id);
    let url = format!("/api/settings/providers/{encoded}");
    receive_json("PATCH", &url, payload).await
}

pub async fn delete_provider(id: &str) -> Result<(), ClientApiError> {
    let encoded = encode_path_segment(id);
    let url = format!("/api/settings/providers/{encoded}");
    send_json::<()>("DELETE", &url, None).await
}

pub async fn test_provider(id: &str) -> Result<ProviderActionResponse, ClientApiError> {
    let encoded = encode_path_segment(id);
    let url = format!("/api/settings/providers/{encoded}/test");
    receive_json_within(RequestTimeout::Long, "POST", &url, &serde_json::json!({})).await
}

pub async fn refresh_provider(id: &str) -> Result<ProviderActionResponse, ClientApiError> {
    let encoded = encode_path_segment(id);
    let url = format!("/api/settings/providers/{encoded}/refresh");
    receive_json_within(RequestTimeout::Long, "POST", &url, &serde_json::json!({})).await
}
