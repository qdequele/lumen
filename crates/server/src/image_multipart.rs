//! The body of `POST /v1/images/edits` (ADR 025): JSON in OpenAI's shape, or
//! `multipart/form-data` as the OpenAI SDKs send an edit.
//!
//! A multipart body is turned into the same [`ImageEditRequest`] a JSON body
//! gives:
//!
//! * each `image` or `image[]` file part becomes one entry of `images`, as a
//!   base64 data URI of its bytes (its media type from the part's
//!   `Content-Type`, else from the file's signature);
//! * a `mask` file part becomes `mask`;
//! * the `model`, `prompt`, `n`, `response_format`, `output_format` and
//!   `stream` text parts fill their fields;
//! * every other text part goes to the extras, as a JSON number, boolean,
//!   array or object when it parses as one (`target_size=512`,
//!   `auto_crop=true`), else as a string.
//!
//! The body limit applies to the whole multipart body, as to JSON. Image
//! bytes are request content: never logged.

use axum::extract::multipart::{MultipartError, MultipartRejection};
use axum::extract::{FromRequest, Multipart, Request};
use axum::http::{header, StatusCode};
use axum::Json;
use base64::Engine;
use lumen_core::{GatewayError, ImageEditRequest, ImageInput};
use serde_json::{Map, Value};

use crate::error::{body_rejection, ApiError, BodyRejection};
use crate::state::AppState;

impl BodyRejection for MultipartRejection {
    fn status(&self) -> StatusCode {
        MultipartRejection::status(self)
    }
    fn body_text(&self) -> String {
        MultipartRejection::body_text(self)
    }
}

impl BodyRejection for MultipartError {
    fn status(&self) -> StatusCode {
        MultipartError::status(self)
    }
    fn body_text(&self) -> String {
        MultipartError::body_text(self)
    }
}

/// Most bytes the text parts holding a JSON object or array may total.
const MAX_JSON_PART_BYTES: usize = 1024 * 1024;

/// Read an edit request from a JSON or multipart body.
///
/// # Errors
/// `LM-1001` for a malformed body, `LM-1002` past the body limit.
pub async fn edit_request(
    state: &AppState,
    request: Request,
) -> Result<ImageEditRequest, ApiError> {
    let is_multipart = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim_start().starts_with("multipart/form-data"));
    let limit = state.body_limit;
    if !is_multipart {
        let Json(req) = Json::<ImageEditRequest>::from_request(request, state)
            .await
            .map_err(|e| body_rejection(&e, limit))?;
        return Ok(req);
    }
    let mut multipart = Multipart::from_request(request, state)
        .await
        .map_err(|e| body_rejection(&e, limit))?;

    let mut fields = Map::new();
    let mut json_bytes = 0_usize;
    let mut images = Vec::new();
    let mut mask = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| body_rejection(&e, limit))?
    {
        let name = field.name().unwrap_or_default().to_owned();
        let is_file = field.file_name().is_some();
        let content_type = field.content_type().map(str::to_owned);
        match name.as_str() {
            "image" | "image[]" | "images" | "images[]" | "mask" if is_file => {
                let bytes = field.bytes().await.map_err(|e| body_rejection(&e, limit))?;
                let input = data_uri(content_type.as_deref(), &bytes)?;
                if name == "mask" {
                    mask = Some(input);
                } else {
                    images.push(input);
                }
            }
            _ => {
                let text = field.text().await.map_err(|e| body_rejection(&e, limit))?;
                // A JSON part is parsed into a tree many times its size.
                if text.trim_start().starts_with(['{', '[']) {
                    json_bytes = json_bytes.saturating_add(text.len());
                    if json_bytes > MAX_JSON_PART_BYTES {
                        return Err(GatewayError::InvalidRequest(format!(
                            "the JSON parts of the form exceed {MAX_JSON_PART_BYTES} bytes"
                        ))
                        .into());
                    }
                }
                let value = if STRING_FIELDS.contains(&name.as_str()) {
                    Value::String(text)
                } else {
                    text_value(&text)
                };
                fields.insert(name, value);
            }
        }
    }

    let mut req: ImageEditRequest = serde_json::from_value(Value::Object(fields))
        .map_err(|e| GatewayError::InvalidRequest(format!("invalid multipart edit: {e}")))?;
    req.images.extend(images);
    if mask.is_some() {
        req.mask = mask;
    }
    Ok(req)
}

/// The fields of the API that are strings: the part's text is their value,
/// whatever it looks like.
const STRING_FIELDS: [&str; 11] = [
    "model",
    "prompt",
    "response_format",
    "output_format",
    "user",
    "size",
    "quality",
    "background",
    "moderation",
    "input_fidelity",
    "style",
];

/// Any other text part as a JSON value: a number, boolean, array or object when it
/// parses as one, else the string itself.
fn text_value(text: &str) -> Value {
    match serde_json::from_str::<Value>(text) {
        Ok(v @ (Value::Number(_) | Value::Bool(_) | Value::Array(_) | Value::Object(_))) => v,
        _ => Value::String(text.to_owned()),
    }
}

/// A file part as a base64 data URI.
fn data_uri(content_type: Option<&str>, bytes: &[u8]) -> Result<ImageInput, GatewayError> {
    if bytes.is_empty() {
        return Err(GatewayError::InvalidRequest(
            "an image part of the edit is empty".to_owned(),
        ));
    }
    let media_type = content_type
        .filter(|t| t.starts_with("image/"))
        .map(str::to_owned)
        .or_else(|| sniff_media_type(bytes).map(str::to_owned))
        .ok_or_else(|| {
            GatewayError::InvalidRequest(
                "an image part of the edit is not a PNG, JPEG, WebP, GIF or SVG image".to_owned(),
            )
        })?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok(ImageInput {
        image_url: format!("data:{media_type};base64,{b64}"),
    })
}

/// The media type of an image from its first bytes.
fn sniff_media_type(bytes: &[u8]) -> Option<&'static str> {
    const SIGNATURES: &[(&[u8], &str)] = &[
        (b"\x89PNG\r\n\x1a\n", "image/png"),
        (b"\xff\xd8\xff", "image/jpeg"),
        (b"GIF8", "image/gif"),
        (b"<svg", "image/svg+xml"),
        (b"<?xml", "image/svg+xml"),
    ];
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    SIGNATURES
        .iter()
        .find(|(sig, _)| bytes.starts_with(sig))
        .map(|(_, t)| *t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_parts_keep_their_json_type() {
        assert_eq!(text_value("512"), Value::from(512));
        assert_eq!(text_value("true"), Value::Bool(true));
        assert_eq!(text_value("a red fox"), Value::from("a red fox"));
        assert_eq!(text_value("\"quoted\""), Value::from("\"quoted\""));
    }

    #[test]
    fn a_file_part_becomes_a_data_uri() {
        let png = b"\x89PNG\r\n\x1a\nrest";
        let input = data_uri(None, png).unwrap();
        assert!(input.image_url.starts_with("data:image/png;base64,"));
        let (media, _) = input.as_data_uri().unwrap();
        assert_eq!(media, "image/png");
        // The part's own image type wins over the signature.
        let input = data_uri(Some("image/webp"), png).unwrap();
        assert!(input.image_url.starts_with("data:image/webp;base64,"));
    }

    #[test]
    fn a_part_that_is_not_an_image_is_refused() {
        assert_eq!(
            data_uri(Some("application/octet-stream"), b"hello")
                .unwrap_err()
                .code(),
            "LM-1001"
        );
        assert_eq!(data_uri(None, b"").unwrap_err().code(), "LM-1001");
    }

    #[test]
    fn signatures_are_recognised() {
        assert_eq!(sniff_media_type(b"\xff\xd8\xff\xe0"), Some("image/jpeg"));
        assert_eq!(
            sniff_media_type(b"RIFF\0\0\0\0WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(sniff_media_type(b"<svg xmlns"), Some("image/svg+xml"));
        assert_eq!(sniff_media_type(b"nope"), None);
    }
}
