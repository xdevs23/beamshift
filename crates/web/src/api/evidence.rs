// SPDX-License-Identifier: AGPL-3.0-only

use wasm_bindgen_futures::JsFuture;
use web_sys::{AbortController, Headers, Request, RequestInit, RequestMode};

use super::deadline::{RequestDeadline, RequestTimeout, TimedResponse};
use super::{ClientApiError, encode_path_segment, parse_server_error};

pub const MAX_EVIDENCE_TEXT_PREVIEW_BYTES: usize = 256 * 1024;
const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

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

fn decode_bounded_utf8(mut bytes: Vec<u8>, max_bytes: usize) -> EvidenceTextBody {
    let truncated = bytes.len() > max_bytes;
    if truncated {
        bytes.truncate(max_bytes);
        bytes.truncate(complete_utf8_len(&bytes));
    }
    let content = bytes.strip_prefix(UTF8_BOM).unwrap_or(&bytes);
    EvidenceTextBody {
        text: String::from_utf8_lossy(content).into_owned(),
        truncated,
    }
}

fn complete_utf8_len(bytes: &[u8]) -> usize {
    let Some(lead_idx) = bytes
        .iter()
        .rposition(|&byte| !is_utf8_continuation_byte(byte))
    else {
        return bytes.len();
    };
    let sequence_len = match bytes[lead_idx] {
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => 1,
    };
    if lead_idx + sequence_len > bytes.len() {
        lead_idx
    } else {
        bytes.len()
    }
}

const fn is_utf8_continuation_byte(byte: u8) -> bool {
    byte & 0xC0 == 0x80
}

pub async fn fetch_evidence_text(
    url: &str,
    max_bytes: usize,
    controller: AbortController,
) -> Result<EvidenceTextBody, ClientApiError> {
    let window = web_sys::window().ok_or(ClientApiError::NoWindow)?;
    let deadline =
        RequestDeadline::start_with_controller(&window, RequestTimeout::Default, controller)?;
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
    if !response.ok() {
        let status = response.status();
        let body = response.read_text().await?;
        return Err(parse_server_error(status, &body));
    }
    let bytes = response.read_prefix(max_bytes.saturating_add(1)).await?;
    Ok(decode_bounded_utf8(bytes, max_bytes))
}

#[cfg(test)]
mod tests {
    use super::decode_bounded_utf8;

    #[test]
    fn bounded_decode_cuts_on_char_boundary_only_past_the_limit() {
        let body = decode_bounded_utf8("aé🚀b".as_bytes().to_vec(), 4);
        assert!(body.truncated);
        assert_eq!(body.text, "aé");

        let exact = decode_bounded_utf8("aé🚀".as_bytes().to_vec(), 7);
        assert!(!exact.truncated);
        assert_eq!(exact.text, "aé🚀");

        let boundary = decode_bounded_utf8("aé🚀b".as_bytes().to_vec(), 7);
        assert!(boundary.truncated);
        assert_eq!(boundary.text, "aé🚀");
    }

    #[test]
    fn bounded_decode_drops_bom_and_replaces_invalid_bytes() {
        let body = decode_bounded_utf8(b"\xEF\xBB\xBFok \xFF end".to_vec(), 64);
        assert!(!body.truncated);
        assert_eq!(body.text, "ok \u{FFFD} end");
    }
}
