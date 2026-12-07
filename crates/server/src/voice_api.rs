// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use beamshift_contracts::VoiceStatusResponse;

use crate::routes::ServerContext;

pub async fn voice_status(State(context): State<Arc<ServerContext>>) -> Json<VoiceStatusResponse> {
    Json(VoiceStatusResponse {
        model_installed: context.voice.is_model_installed(),
    })
}
