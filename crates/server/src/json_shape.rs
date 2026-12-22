//! The limits of [`lumen_core::json_shape`] on every JSON body, checked before
//! it is parsed.

use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, Request, State};
use axum::http::header;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use lumen_core::{GatewayError, JsonShape};

use crate::error::{body_rejection, ApiError};
use crate::state::AppState;

/// A smaller body is not checked: it cannot hold more than a few MiB once
/// parsed, and nearly every request is one.
const UNCHECKED_BYTES: usize = 64 * 1024;

/// Check the number of containers and values of `json`. Text inside strings
/// is not counted. Malformed JSON is left to the parser to refuse.
///
/// # Errors
/// [`GatewayError::InvalidRequest`] (`LM-1001`) naming the limit.
pub fn check(json: &[u8]) -> Result<(), GatewayError> {
    if json.len() < UNCHECKED_BYTES {
        return Ok(());
    }
    match JsonShape::of_text(json).exceeded() {
        Some(limit) => Err(GatewayError::InvalidRequest(format!(
            "the JSON body holds more than {limit}"
        ))),
        None => Ok(()),
    }
}

/// Middleware running [`check`] on every body but multipart ones (whose
/// parts are files). Placed inside the auth layers, so only an authenticated
/// caller's body is buffered here, once: the handler gets the same bytes.
pub async fn limit_json_shape(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    let multipart = headers
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().to_ascii_lowercase().starts_with(b"multipart/"));
    let small = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
        .is_some_and(|len| len < UNCHECKED_BYTES);
    if multipart || small {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    // Read with the request's own extensions: they carry the setting that
    // turns off axum's 2 MiB default, leaving `body_limit` the only limit.
    let readable = Request::from_parts(parts.clone(), body);
    let checked = match Bytes::from_request(readable, &()).await {
        Ok(bytes) => check(&bytes).map(|()| bytes),
        Err(rejection) => Err(body_rejection(&rejection, state.body_limit)),
    };
    match checked {
        Ok(bytes) => {
            next.run(Request::from_parts(parts, Body::from(bytes)))
                .await
        }
        Err(error) => ApiError::from(error).into_response(),
    }
}
