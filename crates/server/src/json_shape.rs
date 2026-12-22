//! A bound on the shape of a JSON body, checked before it is parsed.
//!
//! The body limit bounds bytes, not memory: `{"":0},` is 7 bytes on the wire
//! and over 600 once parsed into a map, so a 10 MiB body could hold about
//! 1 GiB. The number of objects, arrays and values is what decides the cost,
//! and it can be counted on the raw bytes without allocating.

use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, Request, State};
use axum::http::header;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use lumen_core::GatewayError;

use crate::error::{body_rejection, ApiError};
use crate::state::AppState;

/// Most objects and arrays in one body.
pub const MAX_CONTAINERS: usize = 100_000;
/// Most values in one body, counted by their separators.
pub const MAX_VALUES: usize = 1_000_000;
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
    let (mut containers, mut separators) = (0_usize, 0_usize);
    let mut bytes = json.iter();
    while let Some(byte) = bytes.next() {
        match byte {
            b'"' => {
                // Skip the string; an escape hides the byte after it.
                while let Some(byte) = bytes.find(|b| matches!(b, b'"' | b'\\')) {
                    if *byte == b'"' {
                        break;
                    }
                    bytes.next();
                }
            }
            b'{' | b'[' => containers += 1,
            b',' => separators += 1,
            _ => {}
        }
    }
    let refuse = |what: &str, max: usize| {
        Err(GatewayError::InvalidRequest(format!(
            "the JSON body holds more than {max} {what}"
        )))
    };
    if containers > MAX_CONTAINERS {
        return refuse("objects and arrays", MAX_CONTAINERS);
    }
    if separators >= MAX_VALUES {
        return refuse("values", MAX_VALUES);
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    fn array_of(item: &str, count: usize) -> Vec<u8> {
        format!("[{}]", vec![item; count].join(",")).into_bytes()
    }

    #[test]
    fn containers_and_values_are_bounded() {
        assert!(check(&array_of(r#"{"":0}"#, MAX_CONTAINERS - 1)).is_ok());
        assert!(check(&array_of(r#"{"":0}"#, MAX_CONTAINERS)).is_err());
        assert!(check(&array_of("0", MAX_VALUES)).is_ok());
        assert!(check(&array_of("0", MAX_VALUES + 1)).is_err());
    }

    #[test]
    fn text_inside_strings_is_not_counted() {
        let text = r#"{[,\"\\"#.repeat(MAX_VALUES);
        assert!(check(format!(r#"{{"a":"{text}"}}"#).as_bytes()).is_ok());
        // The string really ended: what follows is counted.
        let mut body = format!(r#"["{text}","#).into_bytes();
        body.extend(array_of("[]", MAX_CONTAINERS));
        assert!(check(&body).is_err());
    }
}
