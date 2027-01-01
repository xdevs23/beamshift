// SPDX-License-Identifier: AGPL-3.0-only

use wasm_bindgen_futures::JsFuture;
use web_sys::{Headers, Request, RequestInit, RequestMode};

use super::deadline::{RequestDeadline, RequestTimeout, TimedResponse};
use super::{ClientApiError, encode_path_segment, parse_server_error};

pub const MAX_EVIDENCE_TEXT_PREVIEW_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceTextBody {
    pub text: String,
    pub truncated: bool,
}

#[must_use]
pub fn board_evidence_content_url(project_id: &str, evidence_id: i64, download: bool) -> String {
    let encoded_id = encode_path_segment(project_id);
    if download {
        format!("/api/projects/{encoded_id}/board/evidence/{evidence_id}/content?download=1")
    } else {
        format!("/api/projects/{encoded_id}/board/evidence/{evidence_id}/content")
    }
}

#[must_use]
pub fn truncate_utf8_text(raw: String, max_bytes: usize) -> EvidenceTextBody {
    if raw.len() <= max_bytes {
        return EvidenceTextBody {
            text: raw,
            truncated: false,
        };
    }
    let mut boundary = max_bytes;
    while boundary > 0 && !raw.is_char_boundary(boundary) {
        boundary -= 1;
    }
    EvidenceTextBody {
        text: raw[..boundary].to_owned(),
        truncated: true,
    }
}

pub async fn fetch_evidence_text(
    url: &str,
    max_bytes: usize,
) -> Result<EvidenceTextBody, ClientApiError> {
    let window = web_sys::window().ok_or(ClientApiError::NoWindow)?;
    let deadline = RequestDeadline::start(&window, RequestTimeout::Default)?;
    let init = RequestInit::new();
    init.set_method("GET");
    init.set_mode(RequestMode::SameOrigin);
    init.set_signal(Some(&deadline.borrow().signal()));

    let headers = Headers::new().map_err(|_| ClientApiError::RequestBuild)?;
    headers
        .set("Accept", "text/plain, text/markdown, application/json, */*")
        .map_err(|_| ClientApiError::RequestBuild)?;
    init.set_headers(&headers);

    let request =
        Request::new_with_str_and_init(url, &init).map_err(|_| ClientApiError::RequestBuild)?;
    let pending = JsFuture::from(window.fetch_with_request(&request));
    let response = TimedResponse::receive(pending, deadline).await?;
    let status = response.status();
    let ok = response.ok();
    let body = response.read_text().await?;
    if !ok {
        return Err(parse_server_error(status, &body));
    }
    Ok(truncate_utf8_text(body, max_bytes))
}

#[cfg(test)]
mod tests {
    use super::truncate_utf8_text;

    #[test]
    fn truncates_utf8_preview_text_on_char_boundary() {
        let body = truncate_utf8_text(String::from("aé🚀b"), 4);
        assert!(body.truncated);
        assert_eq!(body.text, "aé");

        let full = truncate_utf8_text(String::from("hello"), 10);
        assert!(!full.truncated);
        assert_eq!(full.text, "hello");
    }
}
