// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_contracts::{
    ApiErrorResponse, AttachTodoRequest, CreateGoalRequest, CreateIdeaRequest,
    CreateProjectRequest, EditGoalRequest, FsBrowseResponse, GoalRecord, IdeaRecord,
    MarkGoalDoneRequest, OpenTabRequest, OpenTabResponse, ProjectRecord, SetDependencyRequest,
    SetPriorityRequest, TabSummary, UpdateProjectRequest, VmCatalogResponse,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{Headers, Request, RequestInit, RequestMode, Response, UrlSearchParams};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientApiError {
    NoWindow,
    RequestBuild,
    Network,
    InvalidResponse,
    Server { status: u16, message: String },
}

impl fmt::Display for ClientApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoWindow => write!(formatter, "browser window is unavailable"),
            Self::RequestBuild => write!(formatter, "failed to prepare request"),
            Self::Network => write!(formatter, "cannot reach beamshift-server"),
            Self::InvalidResponse => write!(formatter, "server returned an unreadable response"),
            Self::Server { message, .. } => formatter.write_str(message),
        }
    }
}

impl Error for ClientApiError {}

pub async fn fetch_projects() -> Result<Vec<ProjectRecord>, ClientApiError> {
    get_json("/api/projects").await
}

pub async fn create_project(payload: &CreateProjectRequest) -> Result<(), ClientApiError> {
    send_json("POST", "/api/projects", Some(payload)).await
}

pub async fn update_project(
    id: &str,
    payload: &UpdateProjectRequest,
) -> Result<(), ClientApiError> {
    let encoded_id = encode_path_segment(id);
    let url = format!("/api/projects/{encoded_id}");
    send_json("PATCH", &url, Some(payload)).await
}

pub async fn delete_project(id: &str) -> Result<(), ClientApiError> {
    let encoded_id = encode_path_segment(id);
    let url = format!("/api/projects/{encoded_id}");
    send_json::<()>("DELETE", &url, None).await
}

pub async fn browse_fs(
    path: Option<&str>,
    show_hidden: bool,
) -> Result<FsBrowseResponse, ClientApiError> {
    let params = UrlSearchParams::new().map_err(|_| ClientApiError::RequestBuild)?;
    if let Some(dir) = path.filter(|value| !value.is_empty()) {
        params.set("path", dir);
    }
    if show_hidden {
        params.set("hidden", "true");
    }
    let query = params.to_string().as_string().unwrap_or_default();
    let url = if query.is_empty() {
        String::from("/api/fs/browse")
    } else {
        format!("/api/fs/browse?{query}")
    };
    get_json(&url).await
}

pub async fn fetch_vms(project_id: Option<&str>) -> Result<VmCatalogResponse, ClientApiError> {
    let url = match project_id.filter(|value| !value.is_empty()) {
        Some(id) => {
            let params = UrlSearchParams::new().map_err(|_| ClientApiError::RequestBuild)?;
            params.set("project_id", id);
            let query = params.to_string().as_string().unwrap_or_default();
            format!("/api/vms?{query}")
        }
        None => String::from("/api/vms"),
    };
    get_json(&url).await
}

pub async fn fetch_tabs(project_id: Option<&str>) -> Result<Vec<TabSummary>, ClientApiError> {
    let url = match project_id.filter(|value| !value.is_empty()) {
        Some(id) => {
            let params = UrlSearchParams::new().map_err(|_| ClientApiError::RequestBuild)?;
            params.set("project_id", id);
            let query = params.to_string().as_string().unwrap_or_default();
            format!("/api/tabs?{query}")
        }
        None => String::from("/api/tabs"),
    };
    get_json(&url).await
}

pub async fn open_tab(
    project_id: &str,
    payload: &OpenTabRequest,
) -> Result<OpenTabResponse, ClientApiError> {
    let encoded_id = encode_path_segment(project_id);
    let url = format!("/api/projects/{encoded_id}/tabs");
    post_json(&url, payload).await
}

pub async fn close_tab(tab_id: &str) -> Result<(), ClientApiError> {
    let encoded_id = encode_path_segment(tab_id);
    let url = format!("/api/tabs/{encoded_id}");
    send_json::<()>("DELETE", &url, None).await
}

pub async fn stop_vm(vm_id: &str) -> Result<(), ClientApiError> {
    let encoded_id = encode_path_segment(vm_id);
    let url = format!("/api/vms/{encoded_id}/stop");
    send_json::<()>("POST", &url, None).await
}

pub async fn fetch_goals(project_id: &str) -> Result<Vec<GoalRecord>, ClientApiError> {
    let encoded_id = encode_path_segment(project_id);
    let url = format!("/api/projects/{encoded_id}/goals");
    get_json(&url).await
}

pub async fn create_goal(
    project_id: &str,
    payload: &CreateGoalRequest,
) -> Result<GoalRecord, ClientApiError> {
    let encoded_id = encode_path_segment(project_id);
    let url = format!("/api/projects/{encoded_id}/goals");
    post_json(&url, payload).await
}

pub async fn edit_goal_text(goal_id: i64, payload: &EditGoalRequest) -> Result<(), ClientApiError> {
    let url = format!("/api/goals/{goal_id}");
    send_json("PATCH", &url, Some(payload)).await
}

pub async fn set_goal_priority(
    goal_id: i64,
    payload: &SetPriorityRequest,
) -> Result<(), ClientApiError> {
    let url = format!("/api/goals/{goal_id}/priority");
    send_json("PUT", &url, Some(payload)).await
}

pub async fn set_goal_dependency(
    goal_id: i64,
    payload: &SetDependencyRequest,
) -> Result<(), ClientApiError> {
    let url = format!("/api/goals/{goal_id}/dependency");
    send_json("PUT", &url, Some(payload)).await
}

pub async fn mark_goal_done(
    goal_id: i64,
    payload: &MarkGoalDoneRequest,
) -> Result<(), ClientApiError> {
    let url = format!("/api/goals/{goal_id}/done");
    send_json("PUT", &url, Some(payload)).await
}

pub async fn unmark_goal_done(goal_id: i64) -> Result<(), ClientApiError> {
    let url = format!("/api/goals/{goal_id}/done");
    send_json::<()>("DELETE", &url, None).await
}

pub async fn clear_goal(goal_id: i64) -> Result<(), ClientApiError> {
    let url = format!("/api/goals/{goal_id}/clear");
    send_json::<()>("POST", &url, None).await
}

pub async fn attach_goal_todo(
    goal_id: i64,
    payload: &AttachTodoRequest,
) -> Result<(), ClientApiError> {
    let url = format!("/api/goals/{goal_id}/todos");
    send_json("POST", &url, Some(payload)).await
}

pub async fn detach_goal_todo(goal_id: i64, entry_number: &str) -> Result<(), ClientApiError> {
    let encoded_entry = encode_path_segment(entry_number);
    let url = format!("/api/goals/{goal_id}/todos/{encoded_entry}");
    send_json::<()>("DELETE", &url, None).await
}

pub async fn fetch_ideas(project_id: &str) -> Result<Vec<IdeaRecord>, ClientApiError> {
    let encoded_id = encode_path_segment(project_id);
    let url = format!("/api/projects/{encoded_id}/ideas");
    get_json(&url).await
}

pub async fn create_idea(
    project_id: &str,
    payload: &CreateIdeaRequest,
) -> Result<IdeaRecord, ClientApiError> {
    let encoded_id = encode_path_segment(project_id);
    let url = format!("/api/projects/{encoded_id}/ideas");
    post_json(&url, payload).await
}

pub async fn relink_idea_to_project(idea_id: i64) -> Result<(), ClientApiError> {
    let url = format!("/api/ideas/{idea_id}/relink-project");
    send_json::<()>("POST", &url, None).await
}

pub async fn delete_idea(idea_id: i64) -> Result<(), ClientApiError> {
    let url = format!("/api/ideas/{idea_id}");
    send_json::<()>("DELETE", &url, None).await
}

async fn post_json<B: Serialize, R: DeserializeOwned>(
    url: &str,
    body: &B,
) -> Result<R, ClientApiError> {
    let encoded = serde_json::to_string(body).map_err(|_| ClientApiError::RequestBuild)?;
    let response = execute_request("POST", url, Some(&encoded)).await?;
    let text = read_text(&response).await?;
    if !response.ok() {
        return Err(parse_server_error(response.status(), &text));
    }
    serde_json::from_str(&text).map_err(|_| ClientApiError::InvalidResponse)
}

async fn get_json<T: DeserializeOwned>(url: &str) -> Result<T, ClientApiError> {
    let response = execute_request("GET", url, None).await?;
    let body = read_text(&response).await?;
    if !response.ok() {
        return Err(parse_server_error(response.status(), &body));
    }
    serde_json::from_str(&body).map_err(|_| ClientApiError::InvalidResponse)
}

async fn send_json<B: Serialize>(
    method: &str,
    url: &str,
    body: Option<&B>,
) -> Result<(), ClientApiError> {
    let encoded = match body {
        Some(value) => {
            Some(serde_json::to_string(value).map_err(|_| ClientApiError::RequestBuild)?)
        }
        None => None,
    };
    let response = execute_request(method, url, encoded.as_deref()).await?;
    if response.ok() {
        return Ok(());
    }
    let text = read_text(&response).await.unwrap_or_default();
    Err(parse_server_error(response.status(), &text))
}

async fn execute_request(
    method: &str,
    url: &str,
    json_body: Option<&str>,
) -> Result<Response, ClientApiError> {
    let window = web_sys::window().ok_or(ClientApiError::NoWindow)?;
    let init = RequestInit::new();
    init.set_method(method);
    init.set_mode(RequestMode::SameOrigin);

    let headers = Headers::new().map_err(|_| ClientApiError::RequestBuild)?;
    headers
        .set("Accept", "application/json")
        .map_err(|_| ClientApiError::RequestBuild)?;
    if let Some(body) = json_body {
        headers
            .set("Content-Type", "application/json")
            .map_err(|_| ClientApiError::RequestBuild)?;
        init.set_body(&JsValue::from_str(body));
    }
    init.set_headers(&headers);

    let request =
        Request::new_with_str_and_init(url, &init).map_err(|_| ClientApiError::RequestBuild)?;
    let promise = window.fetch_with_request(&request);
    let raw = JsFuture::from(promise)
        .await
        .map_err(|_| ClientApiError::Network)?;
    raw.dyn_into::<Response>()
        .map_err(|_| ClientApiError::InvalidResponse)
}

async fn read_text(response: &Response) -> Result<String, ClientApiError> {
    let promise = response
        .text()
        .map_err(|_| ClientApiError::InvalidResponse)?;
    let value = JsFuture::from(promise)
        .await
        .map_err(|_| ClientApiError::InvalidResponse)?;
    value.as_string().ok_or(ClientApiError::InvalidResponse)
}

fn parse_server_error(status: u16, body: &str) -> ClientApiError {
    let message = serde_json::from_str::<ApiErrorResponse>(body).map_or_else(
        |_| format!("Request failed with status {status}."),
        |err| err.message,
    );
    ClientApiError::Server { status, message }
}

fn encode_path_segment(value: &str) -> String {
    js_sys::encode_uri_component(value)
        .as_string()
        .unwrap_or_else(|| value.to_owned())
}
