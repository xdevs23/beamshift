// SPDX-License-Identifier: AGPL-3.0-only

use js_sys::Uint8Array;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    AbortController, ReadableStream, ReadableStreamDefaultReader, ReadableStreamReadResult,
    Response,
};

use super::ClientApiError;

pub(super) async fn read_body_prefix(
    response: &Response,
    controller: &AbortController,
    max_bytes: usize,
) -> Result<Vec<u8>, ClientApiError> {
    let Some(stream) = response.body() else {
        let mut bytes = super::read_text(response).await?.into_bytes();
        bytes.truncate(max_bytes);
        return Ok(bytes);
    };
    let reader = open_reader(&stream)?;
    let mut collected = Vec::new();
    while collected.len() < max_bytes {
        let Some(chunk) = read_chunk(&reader).await? else {
            return Ok(collected);
        };
        append_within_limit(&mut collected, &chunk, max_bytes);
    }
    let cancelled = reader.cancel();
    controller.abort();
    if let Err(err) = JsFuture::from(cancelled).await {
        web_sys::console::warn_2(&"response body cancel failed".into(), &err);
    }
    Ok(collected)
}

fn open_reader(stream: &ReadableStream) -> Result<ReadableStreamDefaultReader, ClientApiError> {
    stream
        .get_reader()
        .dyn_into()
        .map_err(|_| ClientApiError::InvalidResponse)
}

async fn read_chunk(
    reader: &ReadableStreamDefaultReader,
) -> Result<Option<Uint8Array>, ClientApiError> {
    let result = JsFuture::from(reader.read())
        .await
        .map_err(|_| ClientApiError::InvalidResponse)?
        .unchecked_into::<ReadableStreamReadResult>();
    if result.get_done().unwrap_or(false) {
        return Ok(None);
    }
    result
        .get_value()
        .dyn_into()
        .map(Some)
        .map_err(|_| ClientApiError::InvalidResponse)
}

fn append_within_limit(collected: &mut Vec<u8>, chunk: &Uint8Array, max_bytes: usize) {
    let remaining = u32::try_from(max_bytes - collected.len()).unwrap_or(u32::MAX);
    let taken = chunk.length().min(remaining);
    collected.extend(chunk.subarray(0, taken).to_vec());
}
