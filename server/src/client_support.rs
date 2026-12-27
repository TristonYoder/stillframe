//! What an app says it can read. An older app fails on a whole list holding a kind it doesn't know,
//! so those are left out of what it is sent, and kept as they are in what it saves.

use axum::{
    body::{to_bytes, Body},
    extract::Request,
    http::{header, HeaderMap},
    middleware::Next,
    response::Response,
};
use serde_json::Value;

use crate::{assignments::Assignment, ndi::is_key};

/// Comma-separated: `ndi`.
pub const HEADER: &str = "x-stillframe-supports";

pub fn ndi(headers: &HeaderMap) -> bool {
    headers
        .get(HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|x| x.trim() == "ndi"))
}

/// A save from an app that was never shown the NDI outputs says nothing about them.
pub fn keep_ndi(sent: &mut Vec<Assignment>, current: &[Assignment]) {
    sent.retain(|a| !is_key(&a.output_key));
    sent.extend(current.iter().filter(|a| is_key(&a.output_key)).cloned());
}

/// Takes NDI outputs and their jobs out of device and node replies.
pub async fn filter(req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let applies = ["/v1/nodes", "/v1/device", "/v1/pairing"]
        .iter()
        .any(|p| path.starts_with(p))
        && !ndi(req.headers());
    let res = next.run(req).await;
    let json = res
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|t| t.as_bytes().starts_with(b"application/json"));
    if !applies || !json {
        return res;
    }
    let (mut parts, body) = res.into_parts();
    // Built in memory by the handler, so this can't fail part way.
    let bytes = to_bytes(body, usize::MAX).await.unwrap_or_default();
    let Ok(mut value) = serde_json::from_slice::<Value>(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    strip(&mut value);
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(value.to_string()))
}

fn strip(value: &mut Value) {
    match value {
        Value::Array(list) => {
            list.retain(|v| {
                v["kind"] != "ndi"
                    && !(v.get("job").is_some() && v["output_key"].as_str().is_some_and(is_key))
            });
            list.iter_mut().for_each(strip);
        }
        // `wanted_outputs` is only read by apps that know it.
        Value::Object(map) => map
            .iter_mut()
            .filter(|(k, _)| *k != "wanted_outputs")
            .for_each(|(_, v)| strip(v)),
        _ => {}
    }
}
