//! OCR types (ADR 027).
//!
//! The public shape is Mistral's `POST /v1/ocr`: a JSON body naming one
//! document (a PDF or another document by `document_url`, or one image by
//! `image_url`, each a `data:` URI or a remote `http(s)` URL), answered with
//! Markdown per page and the gateway's `usage` (ADR 003).
//!
//! The request keeps what the client sent so a native upstream (Mistral)
//! receives it verbatim: the `document` object and the `pages` value are held
//! as sent, and every field the gateway does not own lands in
//! [`OcrRequest::extra`] (ADR 027, D5). Parsed views sit next to them for the
//! upstreams that need another shape ([`OcrRequest::source`],
//! [`PageSelection::ranges`], [`InlineDocument`]).
//!
//! The document and its text are request content: never logged and never in
//! `usage_log` (D13). [`OcrRequest`]'s `Debug` shows the document's kind,
//! decoded size and media type, never its bytes or its URL; the response's
//! `Debug` shows page counts and text lengths only.

use crate::error::GatewayError;
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};
use std::fmt;
use std::sync::Arc;

/// How a PDF (`%PDF-`) starts once encoded in base64.
const PDF_BASE64_PREFIX: &str = "JVBERi";

/// Bytes of document counted as one expected page at admission when the
/// request names no `pages` (ADR 027, D10).
pub const BYTES_PER_EXPECTED_PAGE: u64 = 100 * 1024;

/// Output tokens reserved per expected page at admission (ADR 027, D10).
pub const RESERVED_TOKENS_PER_PAGE: u64 = 2_000;

/// The `type` of a `document_url` document.
pub const DOCUMENT_URL: &str = "document_url";
/// The `type` of an `image_url` document.
pub const IMAGE_URL: &str = "image_url";

/// Request fields the gateway owns: never kept in [`OcrRequest::extra`].
const OWNED_FIELDS: &[&str] = &[
    "model",
    "document",
    "pages",
    "include_image_base64",
    "image_limit",
    "image_min_size",
    "stream",
];

/// What a document is: a document file (`document_url`: a PDF, an Office
/// file) or a single image (`image_url`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentKind {
    /// A `document_url` document (a PDF or another multi-page document).
    Document,
    /// An `image_url` document (one page image).
    Image,
}

impl DocumentKind {
    /// The wire `type` of this kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Document => DOCUMENT_URL,
            Self::Image => IMAGE_URL,
        }
    }
}

/// The parsed view of a valid document: its kind and its URL (a `data:` URI
/// or an `http(s)` URL). Borrowed from the [`OcrDocument`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct DocumentSource<'a> {
    /// Document or image.
    pub kind: DocumentKind,
    /// The `data:` URI or remote URL, as sent.
    pub url: &'a str,
}

/// Never prints the URL: it is request content (a signed URL is a secret).
impl fmt::Debug for DocumentSource<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DocumentSource")
            .field("kind", &self.kind)
            .field("inline", &self.is_inline())
            .finish_non_exhaustive()
    }
}

impl<'a> DocumentSource<'a> {
    /// Whether the document is inline (a `data:` URI).
    #[must_use]
    pub fn is_inline(&self) -> bool {
        has_prefix(self.url, "data:")
    }

    /// Whether the document is a remote `http(s)` URL the upstream has to
    /// fetch (the gateway never does, ADR 027 D3).
    #[must_use]
    pub fn is_remote(&self) -> bool {
        has_prefix(self.url, "http://") || has_prefix(self.url, "https://")
    }

    /// The inline document, when the URL is a well-formed base64 `data:` URI.
    #[must_use]
    pub fn inline(&self) -> Option<InlineDocument<'a>> {
        InlineDocument::parse(self.url)
    }
}

/// A base64 `data:` URI, split without decoding it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct InlineDocument<'a> {
    /// The media type (`application/pdf`, `image/png`), without parameters.
    pub media_type: &'a str,
    /// The base64 payload, still encoded.
    pub base64: &'a str,
}

/// Media types a `Debug` names; any other is shown as `unknown`, since the
/// media type of a `data:` URI is client-controlled and unchecked text.
const KNOWN_MEDIA_TYPES: &[&str] = &[
    "application/pdf",
    "image/png",
    "image/jpeg",
    "image/jpg",
    "image/gif",
    "image/webp",
    "image/tiff",
    "image/bmp",
    "image/heic",
    "image/heif",
    "image/avif",
    "image/svg+xml",
    "text/plain",
    "text/html",
    "application/msword",
    "application/vnd.ms-excel",
    "application/vnd.ms-powerpoint",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    "application/epub+zip",
];

/// A media type fit for a `Debug`: the known type it names (matched without
/// regard to case), else `unknown`. Never the client's own text.
#[must_use]
pub fn shown_media_type(media_type: &str) -> &'static str {
    KNOWN_MEDIA_TYPES
        .iter()
        .find(|known| known.eq_ignore_ascii_case(media_type.trim()))
        .copied()
        .unwrap_or("unknown")
}

/// Never prints the payload, nor a media type it does not know.
impl fmt::Debug for InlineDocument<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InlineDocument")
            .field("media_type", &shown_media_type(self.media_type))
            .field("bytes", &format_args!("<{} bytes>", self.decoded_len()))
            .finish()
    }
}

impl<'a> InlineDocument<'a> {
    /// Split `data:<media type>[;params];base64,<payload>`; `None` for any
    /// other URL, a URI that is not base64, or an empty media type or
    /// payload.
    #[must_use]
    pub fn parse(url: &'a str) -> Option<Self> {
        if !has_prefix(url, "data:") {
            return None;
        }
        let (meta, payload) = url[5..].split_once(',')?;
        let mut params = meta.split(';');
        let media_type = params.next()?.trim();
        let is_base64 = params.any(|p| p.trim().eq_ignore_ascii_case("base64"));
        if !is_base64 || media_type.is_empty() || payload.is_empty() {
            return None;
        }
        Some(Self {
            media_type,
            base64: payload,
        })
    }

    /// Whether this is an image: an `image/*` media type, over bytes that are
    /// not a PDF's (some upstreams read the bytes and ignore the type).
    #[must_use]
    pub fn is_image(&self) -> bool {
        has_prefix(self.media_type, "image/") && !self.is_pdf()
    }

    /// Whether the bytes start like a PDF's, whatever the media type says.
    #[must_use]
    pub fn is_pdf(&self) -> bool {
        self.base64.trim_start().starts_with(PDF_BASE64_PREFIX)
    }

    /// The decoded size in bytes, computed from the payload's length without
    /// decoding it (padding excluded).
    #[must_use]
    pub fn decoded_len(&self) -> u64 {
        let chars = self.base64.trim_end().trim_end_matches('=').len();
        let chars = u64::try_from(chars).unwrap_or(u64::MAX);
        chars / 4 * 3
            + match chars % 4 {
                2 => 1,
                3 => 2,
                _ => 0,
            }
    }

    /// Decode the payload (for an upstream that takes raw bytes). Never on
    /// the admission path.
    ///
    /// # Errors
    /// `LM-1001` when the payload is not valid base64.
    pub fn decode(&self) -> Result<Vec<u8>, GatewayError> {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD
            .decode(self.base64.trim_end())
            .map_err(|_| {
                GatewayError::InvalidRequest(
                    "`document` is not valid base64 after `;base64,`".to_owned(),
                )
            })
    }
}

/// Case-insensitive ASCII prefix test.
fn has_prefix(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// The `document` of an OCR request, held exactly as the client sent it so
/// a native upstream receives it verbatim (Mistral's `document_name` and any
/// field it adds included). [`source`](Self::source) is the parsed view.
///
/// The value is shared: a clone is a reference-count bump, never a copy of
/// the document (a base64 PDF can be as large as `server.body_limit`), so
/// the request can be copied per attempt and per key for free.
#[derive(Clone, PartialEq, Default)]
pub struct OcrDocument {
    raw: Arc<Value>,
}

impl OcrDocument {
    /// A document from the JSON value the client sent (any value: the
    /// request's [`validate`](OcrRequest::validate) judges it).
    #[must_use]
    pub fn from_value(raw: Value) -> Self {
        Self { raw: Arc::new(raw) }
    }

    /// A `document_url` document.
    #[must_use]
    pub fn document_url(url: impl Into<String>) -> Self {
        let mut map = Map::new();
        map.insert("type".to_owned(), Value::from(DOCUMENT_URL));
        map.insert(DOCUMENT_URL.to_owned(), Value::String(url.into()));
        Self::from_value(Value::Object(map))
    }

    /// An `image_url` document (the URL as a string).
    #[must_use]
    pub fn image_url(url: impl Into<String>) -> Self {
        let mut map = Map::new();
        map.insert("type".to_owned(), Value::from(IMAGE_URL));
        map.insert(IMAGE_URL.to_owned(), Value::String(url.into()));
        Self::from_value(Value::Object(map))
    }

    /// The same document with its URL replaced by `url` (a rescaled image,
    /// ADR 031), every other field kept. The replaced URL is not copied. A
    /// document that is not valid is returned as it is.
    #[must_use]
    pub fn with_url(&self, url: String) -> Self {
        let (Some(source), Value::Object(map)) = (self.source(), self.raw.as_ref()) else {
            return self.clone();
        };
        let field = source.kind.as_str();
        let mut copy: Map<String, Value> = map
            .iter()
            .filter(|(k, _)| *k != field)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let value = match map.get(field) {
            Some(Value::Object(inner)) => {
                let mut inner: Map<String, Value> = inner
                    .iter()
                    .filter(|(k, _)| *k != "url")
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                inner.insert("url".to_owned(), Value::String(url));
                Value::Object(inner)
            }
            _ => Value::String(url),
        };
        copy.insert(field.to_owned(), value);
        Self::from_value(Value::Object(copy))
    }

    /// The document as the client sent it.
    #[must_use]
    pub fn as_value(&self) -> &Value {
        &self.raw
    }

    /// The parsed view, or `None` for a document the gateway refuses (see
    /// [`check`](Self::check) for why).
    #[must_use]
    pub fn source(&self) -> Option<DocumentSource<'_>> {
        self.check().ok()
    }

    /// The parsed view, or why the document is refused (`LM-1001`).
    ///
    /// `type` names the kind; without it, the one of `document_url` and
    /// `image_url` present does. `image_url` is a string or `{ "url": ... }`.
    /// The URL is a base64 `data:` URI or an `http(s)` URL.
    ///
    /// # Errors
    /// `LM-1001`: a missing or non-object document, a `file` document (the
    /// gateway has no Files API), an unknown `type`, a missing or non-string
    /// URL, any other URL scheme, a malformed `data:` URI, or an inline
    /// `image_url` that does not hold an image.
    pub fn check(&self) -> Result<DocumentSource<'_>, GatewayError> {
        let invalid = |msg: &str| Err(GatewayError::InvalidRequest(msg.to_owned()));
        let map = match self.raw.as_ref() {
            Value::Null => return invalid(
                "`document` is required: { \"type\": \"document_url\", \"document_url\": ... } \
                     or { \"type\": \"image_url\", \"image_url\": ... }",
            ),
            Value::Object(map) => map,
            _ => return invalid("`document` must be an object"),
        };
        let kind = match map.get("type") {
            Some(Value::String(t)) if t == DOCUMENT_URL => DocumentKind::Document,
            Some(Value::String(t)) if t == IMAGE_URL => DocumentKind::Image,
            Some(Value::String(t)) if t == "file" => {
                return invalid(
                    "`document` of type \"file\" is not supported: the gateway has no Files \
                     API; send the document as a `data:` URI or a URL",
                )
            }
            Some(_) => return invalid("`document.type` must be \"document_url\" or \"image_url\""),
            None if map.contains_key(DOCUMENT_URL) => DocumentKind::Document,
            None if map.contains_key(IMAGE_URL) => DocumentKind::Image,
            None if map.contains_key("file_id") => {
                return invalid(
                    "`document` of type \"file\" is not supported: the gateway has no Files \
                     API; send the document as a `data:` URI or a URL",
                )
            }
            None => return invalid("`document` must carry a `document_url` or an `image_url`"),
        };
        let url = match (kind, map.get(kind.as_str())) {
            (_, Some(Value::String(url))) => url.as_str(),
            (DocumentKind::Image, Some(Value::Object(inner))) => match inner.get("url") {
                Some(Value::String(url)) => url.as_str(),
                _ => return invalid("`document.image_url.url` must be a string"),
            },
            (DocumentKind::Document, _) => {
                return invalid("`document.document_url` must be a string URL")
            }
            (DocumentKind::Image, _) => {
                return invalid("`document.image_url` must be a string URL or { \"url\": ... }")
            }
        };
        let source = DocumentSource { kind, url };
        if source.is_inline() {
            let Some(inline) = source.inline() else {
                return invalid(
                    "the document's `data:` URI must be `data:<media type>;base64,<data>`",
                );
            };
            // An image is one page, reserved and priced as such, so what is
            // sent as one must be one.
            if kind == DocumentKind::Image && !inline.is_image() {
                let held = if inline.is_pdf() {
                    "application/pdf"
                } else {
                    shown_media_type(inline.media_type)
                };
                return invalid(&format!(
                    "an `image_url` data URI must hold an image (`data:image/...`), not \
                     {held}; send a PDF or another document as a `document_url`"
                ));
            }
        } else {
            // A remote URL needs something after its own scheme: `http://a`
            // is a URL, a bare `https://` is not.
            let scheme = ["http://", "https://"]
                .into_iter()
                .find(|scheme| has_prefix(url, scheme));
            if scheme.is_none_or(|scheme| url.len() <= scheme.len()) {
                return invalid("the document must be a base64 `data:` URI or an `http(s)` URL");
            }
        }
        Ok(source)
    }
}

/// Never prints the URL or the bytes: kind, inline or remote, media type (a
/// known one, else `unknown`) and decoded size only (ADR 027, D13).
impl fmt::Debug for OcrDocument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("OcrDocument");
        match self.source() {
            Some(source) => {
                s.field("kind", &source.kind);
                match source.inline() {
                    Some(inline) => s
                        .field("source", &"data")
                        .field("media_type", &shown_media_type(inline.media_type))
                        .field("bytes", &format_args!("<{} bytes>", inline.decoded_len())),
                    None => s.field("source", &"remote"),
                };
            }
            None => {
                s.field("valid", &false);
            }
        }
        s.finish_non_exhaustive()
    }
}

/// The pages to OCR: a list of 0-based indexes or Mistral's range string
/// (`"0-5"`, `"0,2-4"`). The value is kept as sent (a native upstream gets it
/// verbatim); [`ranges`](Self::ranges) is the normalised view.
#[derive(Debug, Clone, PartialEq)]
pub struct PageSelection {
    raw: Value,
    /// Inclusive, sorted, merged index ranges.
    ranges: Vec<(u32, u32)>,
}

impl PageSelection {
    /// Parse the client's `pages` value.
    ///
    /// # Errors
    /// `LM-1001`: an empty list, an index that is not a non-negative integer,
    /// or a string that is not a comma-separated list of `N` and `N-M`
    /// (`N <= M`).
    pub fn parse(raw: Value) -> Result<Self, GatewayError> {
        const SHAPE: &str = "`pages` must be a list of 0-based page indexes or a range \
                             string such as \"0-5\" or \"0,2-4\"";
        let invalid = || GatewayError::InvalidRequest(SHAPE.to_owned());
        let index = |v: &Value| v.as_u64().and_then(|n| u32::try_from(n).ok());
        let mut ranges = Vec::new();
        match &raw {
            Value::Array(items) => {
                for item in items {
                    let n = index(item).ok_or_else(invalid)?;
                    ranges.push((n, n));
                }
            }
            Value::String(text) => {
                for item in text.split(',') {
                    let item = item.trim();
                    let parse = |s: &str| -> Option<u32> {
                        let s = s.trim();
                        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                            return None;
                        }
                        s.parse().ok()
                    };
                    let range = match item.split_once('-') {
                        Some((a, b)) => parse(a).zip(parse(b)).filter(|(a, b)| a <= b),
                        None => parse(item).map(|n| (n, n)),
                    };
                    ranges.push(range.ok_or_else(invalid)?);
                }
            }
            _ => return Err(invalid()),
        }
        if ranges.is_empty() {
            return Err(GatewayError::InvalidRequest(
                "`pages` must name at least one page".to_owned(),
            ));
        }
        ranges.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
        for (start, end) in ranges {
            match merged.last_mut() {
                Some(last) if start <= last.1.saturating_add(1) => last.1 = last.1.max(end),
                _ => merged.push((start, end)),
            }
        }
        Ok(Self {
            raw,
            ranges: merged,
        })
    }

    /// A selection of the given indexes, sent as a list.
    ///
    /// # Errors
    /// `LM-1001` for an empty list.
    pub fn from_indexes(indexes: &[u32]) -> Result<Self, GatewayError> {
        Self::parse(Value::Array(
            indexes.iter().map(|&i| Value::from(i)).collect(),
        ))
    }

    /// The value as the client sent it.
    #[must_use]
    pub fn as_value(&self) -> &Value {
        &self.raw
    }

    /// The selected pages as inclusive, sorted, non-overlapping 0-based
    /// ranges (`"0,2-4"` and `[4, 0, 2, 3]` both give `[(0, 0), (2, 4)]`).
    #[must_use]
    pub fn ranges(&self) -> &[(u32, u32)] {
        &self.ranges
    }

    /// The selected 0-based indexes, ascending, each once.
    pub fn indexes(&self) -> impl Iterator<Item = u32> + '_ {
        self.ranges.iter().flat_map(|&(a, b)| a..=b)
    }

    /// How many distinct pages are selected.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.ranges.iter().map(|&(a, b)| u64::from(b - a) + 1).sum()
    }
}

/// An OCR request (`POST /v1/ocr`, ADR 027 D2).
#[derive(Clone, PartialEq, Default)]
pub struct OcrRequest {
    /// Client-facing model id (the upstream id once routed).
    pub model: String,
    /// The document, as sent.
    pub document: OcrDocument,
    /// The pages to OCR, when the client chose some.
    pub pages: Option<PageSelection>,
    /// Mistral: return the extracted images as base64.
    pub include_image_base64: Option<bool>,
    /// Mistral: the most images to extract.
    pub image_limit: Option<u64>,
    /// Mistral: the least size of an extracted image.
    pub image_min_size: Option<u64>,
    /// Streaming is not served; `true` is refused (D14).
    pub stream: bool,
    /// Every other field (`table_format`, `extract_header`,
    /// `document_annotation_format`, ...), forwarded by a native upstream
    /// and dropped by the others (D5). Shared like the document, so a clone
    /// of the request never copies an annotation schema.
    pub extra: Arc<Map<String, Value>>,
}

/// Shows the document's kind, size and media type, the page count and the
/// names of the extra fields; never the document, its URL or an extra value
/// (an annotation prompt is content too).
impl fmt::Debug for OcrRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OcrRequest")
            .field("model", &self.model)
            .field("document", &self.document)
            .field("pages", &self.pages.as_ref().map(PageSelection::count))
            .field("include_image_base64", &self.include_image_base64)
            .field("image_limit", &self.image_limit)
            .field("image_min_size", &self.image_min_size)
            .field("stream", &self.stream)
            .field("extra", &self.extra.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl OcrRequest {
    /// Read a request from its JSON body. Field types are checked here; the
    /// contract (a blank model, an unusable document, `stream`) is
    /// [`validate`](Self::validate)'s.
    ///
    /// # Errors
    /// `LM-1001` for a body that is not an object, a non-string `model`, a
    /// malformed `pages`, a non-boolean `include_image_base64` or `stream`,
    /// or a non-integer `image_limit` / `image_min_size`.
    pub fn from_json(body: Value) -> Result<Self, GatewayError> {
        let invalid = |msg: &str| GatewayError::InvalidRequest(msg.to_owned());
        let Value::Object(mut map) = body else {
            return Err(invalid("the body must be a JSON object"));
        };
        let model = match map.remove("model") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(s)) => s,
            Some(_) => return Err(invalid("`model` must be a string")),
        };
        let document = OcrDocument::from_value(map.remove("document").unwrap_or(Value::Null));
        let pages = match map.remove("pages") {
            None | Some(Value::Null) => None,
            Some(raw) => Some(PageSelection::parse(raw)?),
        };
        let flag = |v: Option<Value>, name: &str| match v {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Bool(b)) => Ok(Some(b)),
            Some(_) => Err(GatewayError::InvalidRequest(format!(
                "`{name}` must be true or false"
            ))),
        };
        let count = |v: Option<Value>, name: &str| match v {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v.as_u64().map(Some).ok_or_else(|| {
                GatewayError::InvalidRequest(format!("`{name}` must be a non-negative integer"))
            }),
        };
        let include_image_base64 =
            flag(map.remove("include_image_base64"), "include_image_base64")?;
        let image_limit = count(map.remove("image_limit"), "image_limit")?;
        let image_min_size = count(map.remove("image_min_size"), "image_min_size")?;
        let stream = flag(map.remove("stream"), "stream")?.unwrap_or(false);
        debug_assert!(OWNED_FIELDS.iter().all(|f| !map.contains_key(*f)));
        Ok(Self {
            model,
            document,
            pages,
            include_image_base64,
            image_limit,
            image_min_size,
            stream,
            extra: Arc::new(map),
        })
    }

    /// Check the request contract before any routing or upstream call.
    ///
    /// # Errors
    /// `LM-1001` naming the offending field: a blank `model`, a document
    /// [`OcrDocument::check`] refuses, or `stream = true`.
    pub fn validate(&self) -> Result<(), GatewayError> {
        if self.model.trim().is_empty() {
            return Err(GatewayError::InvalidRequest(
                "`model` must not be empty".to_owned(),
            ));
        }
        self.document.check()?;
        if self.stream {
            return Err(GatewayError::InvalidRequest(
                "`stream` is not supported for OCR".to_owned(),
            ));
        }
        Ok(())
    }

    /// The document's parsed view (`None` before a successful
    /// [`validate`](Self::validate)).
    #[must_use]
    pub fn source(&self) -> Option<DocumentSource<'_>> {
        self.document.source()
    }

    /// Whether the document is a single image (`image_url`).
    #[must_use]
    pub fn is_image(&self) -> bool {
        self.source().is_some_and(|s| s.kind == DocumentKind::Image)
    }

    /// Whether the document is a document file (`document_url`).
    #[must_use]
    pub fn is_document(&self) -> bool {
        self.source()
            .is_some_and(|s| s.kind == DocumentKind::Document)
    }

    /// Whether the document is a remote URL the upstream must fetch.
    #[must_use]
    pub fn is_remote(&self) -> bool {
        self.source().is_some_and(|s| s.is_remote())
    }

    /// The inline (`data:`) document, if it is one.
    #[must_use]
    pub fn inline(&self) -> Option<InlineDocument<'_>> {
        self.source().and_then(|s| s.inline())
    }

    /// The pages admission expects (ADR 027, D10): 1 for an image, the
    /// number of `pages` when given, else one page per
    /// [`BYTES_PER_EXPECTED_PAGE`] of an inline document, at least 1 (a
    /// remote document's size is unknown: 1).
    #[must_use]
    pub fn expected_pages(&self) -> u64 {
        if self.is_image() {
            return 1;
        }
        if let Some(pages) = &self.pages {
            return pages.count().max(1);
        }
        self.inline().map_or(1, |inline| {
            inline
                .decoded_len()
                .div_ceil(BYTES_PER_EXPECTED_PAGE)
                .max(1)
        })
    }

    /// The pages a budget reserves: [`expected_pages`](Self::expected_pages),
    /// but `unknown_length` for a remote document whose request names no
    /// `pages`, since nothing tells its length before it is billed.
    #[must_use]
    pub fn reserved_pages(&self, unknown_length: u64) -> u64 {
        if self.pages.is_none() && self.is_document() && self.is_remote() {
            unknown_length.max(1)
        } else {
            self.expected_pages()
        }
    }
}

/// The body a native (Mistral-format) upstream receives: `model`, the
/// `document` and `pages` as sent, the known optional fields that are set,
/// then every extra field. `stream` is never sent.
impl Serialize for OcrRequest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("model", &self.model)?;
        map.serialize_entry("document", self.document.as_value())?;
        if let Some(pages) = &self.pages {
            map.serialize_entry("pages", pages.as_value())?;
        }
        if let Some(v) = self.include_image_base64 {
            map.serialize_entry("include_image_base64", &v)?;
        }
        if let Some(v) = self.image_limit {
            map.serialize_entry("image_limit", &v)?;
        }
        if let Some(v) = self.image_min_size {
            map.serialize_entry("image_min_size", &v)?;
        }
        for (k, v) in self.extra.iter() {
            if !OWNED_FIELDS.contains(&k.as_str()) {
                map.serialize_entry(k, v)?;
            }
        }
        map.end()
    }
}

/// Read a request from its JSON body, as [`OcrRequest::from_json`] does
/// (without [`OcrRequest::validate`]).
impl<'de> Deserialize<'de> for OcrRequest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Self::from_json(value).map_err(serde::de::Error::custom)
    }
}

/// One OCR'd page (ADR 027, D4).
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct OcrPage {
    /// 0-based index of the page in the document.
    pub index: u32,
    /// The page's text, as Markdown (plain text from a text-only service).
    #[serde(default)]
    pub markdown: String,
    /// Images extracted from the page, as the upstream gave them.
    #[serde(default)]
    pub images: Vec<Value>,
    /// The page's dimensions (`dpi`, `height`, `width`), `null` when the
    /// upstream gives none.
    #[serde(default)]
    pub dimensions: Option<Value>,
    /// The page was cut short at the token limit (D7). Serialized only when
    /// true.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// Every other page field the upstream returned (`tables`, `hyperlinks`,
    /// `header`, `footer`, ...), passed through (D5).
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl OcrPage {
    /// A page with only its index and text.
    #[must_use]
    pub fn new(index: u32, markdown: impl Into<String>) -> Self {
        Self {
            index,
            markdown: markdown.into(),
            images: Vec::new(),
            dimensions: None,
            truncated: false,
            extra: Map::new(),
        }
    }
}

/// Never prints the text: index, text length and the names of the other
/// fields only.
impl fmt::Debug for OcrPage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OcrPage")
            .field("index", &self.index)
            .field("markdown", &format_args!("<{} bytes>", self.markdown.len()))
            .field("images", &self.images.len())
            .field("truncated", &self.truncated)
            .field("extra", &self.extra.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

/// The upstream's own accounting of the document (Mistral's `usage_info`).
/// `Debug` shows the two counts only: an extra field is the upstream's own
/// text and is passed through to the client, never printed.
#[derive(Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct OcrUsageInfo {
    /// Pages the upstream processed.
    #[serde(default)]
    pub pages_processed: u64,
    /// The document's size in bytes, `null` when unknown.
    #[serde(default)]
    pub doc_size_bytes: Option<u64>,
    /// Any other field the upstream reported.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl fmt::Debug for OcrUsageInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OcrUsageInfo")
            .field("pages_processed", &self.pages_processed)
            .field("doc_size_bytes", &self.doc_size_bytes)
            .finish_non_exhaustive()
    }
}

/// The gateway's usage for an OCR call (ADR 003, ADR 027 D4 and D9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OcrUsage {
    /// Input tokens (the page images).
    #[serde(default)]
    pub prompt_tokens: u64,
    /// Output tokens (the returned text).
    #[serde(default)]
    pub completion_tokens: u64,
    /// `prompt_tokens + completion_tokens`.
    #[serde(default)]
    pub total_tokens: u64,
    /// Pages counted.
    #[serde(default)]
    pub pages: u64,
    /// `Some(true)` when the gateway derived a count itself; omitted for
    /// upstream-reported usage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated: Option<bool>,
}

/// An OCR response (ADR 027, D4).
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct OcrResponse {
    /// The model that answered, as the upstream names it.
    #[serde(default)]
    pub model: String,
    /// The pages, in the upstream's order. Required when read from an
    /// upstream: a success with no `pages` is a shape error, never an empty
    /// answer that is counted and billed.
    pub pages: Vec<OcrPage>,
    /// The upstream's accounting of the document.
    #[serde(default)]
    pub usage_info: OcrUsageInfo,
    /// Usage. A provider sets it only when its upstream reported token
    /// counts; the gateway fills it before answering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<OcrUsage>,
    /// Every other top-level field the upstream returned
    /// (`document_annotation`, ...), passed through (D5). Never holds
    /// `model`, `pages`, `usage_info` or `usage`.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Never prints the text.
impl fmt::Debug for OcrResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OcrResponse")
            .field("model", &self.model)
            .field("pages", &self.pages)
            .field("usage_info", &self.usage_info)
            .field("usage", &self.usage)
            .field("extra", &self.extra.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl OcrResponse {
    /// The pages counted (D9): the upstream's `pages_processed`, else the
    /// number of pages returned.
    #[must_use]
    pub fn pages_counted(&self) -> u64 {
        match self.usage_info.pages_processed {
            0 => u64::try_from(self.pages.len()).unwrap_or(u64::MAX),
            n => n,
        }
    }
}

/// Longest [`OcrPrompt`], in bytes (ADR 027, D6): the cap of a virtual
/// model's preset `system_prompt` (ADR 014).
pub const MAX_OCR_PROMPT_BYTES: usize = 32 * 1024;

/// A chat-backed OCR model's prompt (`ocr_prompt`, ADR 027 D6): operator
/// configuration, never client-supplied. Like a virtual model's preset
/// prompt (ADR 014) it is never logged and never echoed in an error: its
/// `Debug` shows its length only. Serialized as the plain string (the admin
/// config API returns it, behind the master key, as it returns presets).
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OcrPrompt(String);

impl OcrPrompt {
    /// A prompt holding `text`.
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }

    /// The prompt text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Why this prompt is refused, if it is: blank, or longer than
    /// [`MAX_OCR_PROMPT_BYTES`]. The reason never quotes the prompt.
    #[must_use]
    pub fn problem(&self) -> Option<String> {
        if self.0.trim().is_empty() {
            return Some("`ocr_prompt` must not be blank".to_owned());
        }
        if self.0.len() > MAX_OCR_PROMPT_BYTES {
            return Some(format!(
                "`ocr_prompt` is {} bytes; the limit is 32 KiB",
                self.0.len()
            ));
        }
        None
    }
}

/// Never prints the text.
impl fmt::Debug for OcrPrompt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "OcrPrompt(<{} bytes>)", self.0.len())
    }
}

/// What input an OCR target takes, declared by its provider so the gateway
/// can refuse or skip a target before any upstream call (ADR 027, D3, D6,
/// D12). Non-exhaustive: build it with [`OcrInputSupport::new`] or a
/// constant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct OcrInputSupport {
    /// Takes `document_url` documents (PDFs); `false` for image-only
    /// targets.
    pub documents: bool,
    /// Fetches a remote `http(s)` URL itself; `false` for targets that take
    /// inline (`data:`) input only.
    pub remote_urls: bool,
    /// The most pages one call processes and bills, when the target has a
    /// limit (Textract's `DetectDocumentText`: 1). Admission reserves no
    /// more than this ([`reserved_pages`](Self::reserved_pages)).
    pub max_pages: Option<u64>,
    /// The inline image media types the target takes, when it takes only
    /// some (lowercase; a chat-backed model on Bedrock Converse: PNG, JPEG,
    /// GIF, WebP). `None`: any image.
    pub image_types: Option<&'static [&'static str]>,
}

impl OcrInputSupport {
    /// Documents and images, inline or remote (Mistral, Azure Document
    /// Intelligence).
    pub const ANY: Self = Self::new(true, true);

    /// A target taking `documents` (or images only) and `remote_urls` (or
    /// inline input only), any number of pages and any image type.
    #[must_use]
    pub const fn new(documents: bool, remote_urls: bool) -> Self {
        Self {
            documents,
            remote_urls,
            max_pages: None,
            image_types: None,
        }
    }

    /// The same target, processing at most `max_pages` pages per call.
    #[must_use]
    pub const fn with_max_pages(mut self, max_pages: u64) -> Self {
        self.max_pages = Some(max_pages);
        self
    }

    /// The same target, taking only these inline image media types
    /// (lowercase).
    #[must_use]
    pub const fn with_image_types(mut self, image_types: &'static [&'static str]) -> Self {
        self.image_types = Some(image_types);
        self
    }

    /// The pages `req` is known to take on this target (ADR 027, D10):
    /// [`OcrRequest::expected_pages`], capped at
    /// [`max_pages`](Self::max_pages), at least 1.
    #[must_use]
    pub fn expected_pages(&self, req: &OcrRequest) -> u64 {
        self.capped(req.expected_pages())
    }

    /// The pages a budget reserves for `req` on this target (ADR 027, D10):
    /// [`OcrRequest::reserved_pages`], capped the same way.
    #[must_use]
    pub fn reserved_pages(&self, req: &OcrRequest, unknown_length: u64) -> u64 {
        self.capped(req.reserved_pages(unknown_length))
    }

    fn capped(&self, pages: u64) -> u64 {
        self.max_pages.map_or(pages, |max| pages.min(max)).max(1)
    }

    /// Why this target cannot take `req`, if it cannot: `LM-1001` for a
    /// document sent to an image-only target or an inline image of a type it
    /// does not take (naming `model`, and the type when it is a known one),
    /// `LM-2004` for a remote URL sent to a target that cannot fetch one
    /// (naming `provider`).
    #[must_use]
    pub fn refusal(&self, req: &OcrRequest, model: &str, provider: &str) -> Option<GatewayError> {
        if req.is_document() && !self.documents {
            return Some(GatewayError::InvalidRequest(format!(
                "model '{model}' takes images only: send the document's pages as \
                 `image_url` documents, or name a model that takes documents"
            )));
        }
        if req.is_remote() && !self.remote_urls {
            return Some(GatewayError::ImageUrlNotSupported {
                provider: provider.to_owned(),
            });
        }
        if let (true, Some(types), Some(inline)) = (req.is_image(), self.image_types, req.inline())
        {
            let media_type = inline.media_type.trim();
            if !types.iter().any(|t| t.eq_ignore_ascii_case(media_type)) {
                return Some(GatewayError::InvalidRequest(format!(
                    "model '{model}' does not take {} images (it takes {})",
                    shown_media_type(media_type),
                    types.join(", ")
                )));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
    const PDF: &str = "data:application/pdf;base64,JVBERi0xLjcK";

    fn req(body: Value) -> OcrRequest {
        OcrRequest::from_json(body).expect("parses")
    }

    fn image() -> Value {
        json!({ "model": "m", "document": { "type": "image_url", "image_url": PNG } })
    }

    #[test]
    fn a_valid_request_keeps_its_fields_and_extras() {
        let r = req(json!({
            "model": "m",
            "document": { "type": "document_url", "document_url": PDF, "document_name": "a.pdf" },
            "pages": "0,2-4",
            "include_image_base64": true,
            "image_limit": 3,
            "table_format": "html",
        }));
        r.validate().unwrap();
        assert!(r.is_document() && !r.is_image() && !r.is_remote());
        assert_eq!(r.include_image_base64, Some(true));
        assert_eq!(r.image_limit, Some(3));
        assert_eq!(r.extra.len(), 1);
        assert_eq!(r.extra["table_format"], "html");
        // Forwarded as sent.
        let wire = serde_json::to_value(&r).unwrap();
        assert_eq!(wire["pages"], "0,2-4");
        assert_eq!(wire["document"]["document_name"], "a.pdf");
        assert_eq!(wire["table_format"], "html");
        assert!(wire.get("stream").is_none());
    }

    #[test]
    fn contract_violations_are_lm_1001() {
        let cases = [
            ("missing model", json!({ "document": { "image_url": PNG } })),
            (
                "blank model",
                json!({ "model": " ", "document": { "image_url": PNG } }),
            ),
            ("missing document", json!({ "model": "m" })),
            (
                "document not an object",
                json!({ "model": "m", "document": PNG }),
            ),
            (
                "file",
                json!({ "model": "m", "document": { "type": "file", "file_id": "f" } }),
            ),
            (
                "untyped file",
                json!({ "model": "m", "document": { "file_id": "f" } }),
            ),
            (
                "unknown type",
                json!({ "model": "m", "document": { "type": "audio_url", "audio_url": PNG } }),
            ),
            (
                "ftp",
                json!({ "model": "m", "document": { "document_url": "ftp://x/a.pdf" } }),
            ),
            (
                "file scheme",
                json!({ "model": "m", "document": { "document_url": "file:///etc/passwd" } }),
            ),
            (
                "bare https",
                json!({ "model": "m", "document": { "document_url": "https://" } }),
            ),
            (
                "not base64",
                json!({ "model": "m", "document": { "image_url": "data:image/png,abc" } }),
            ),
            (
                "no media type",
                json!({ "model": "m", "document": { "image_url": "data:;base64,abc" } }),
            ),
            (
                "url not a string",
                json!({ "model": "m", "document": { "document_url": 3 } }),
            ),
            (
                "image_url object without url",
                json!({ "model": "m", "document": { "image_url": { "href": PNG } } }),
            ),
            (
                "stream",
                json!({ "model": "m", "document": { "image_url": PNG }, "stream": true }),
            ),
        ];
        for (case, body) in cases {
            let err = OcrRequest::from_json(body)
                .and_then(|r| r.validate())
                .unwrap_err();
            assert_eq!(err.code(), "LM-1001", "{case}");
        }
    }

    #[test]
    fn a_remote_url_needs_more_than_its_own_scheme() {
        for url in ["http://a", "https://a", "HTTP://a"] {
            let r = req(json!({ "model": "m", "document": { "document_url": url } }));
            r.validate().unwrap_or_else(|e| panic!("{url}: {e}"));
            assert!(r.is_remote(), "{url}");
        }
        for url in ["http://", "https://", "http:/", "https:"] {
            let r = req(json!({ "model": "m", "document": { "document_url": url } }));
            assert_eq!(r.validate().unwrap_err().code(), "LM-1001", "{url}");
        }
    }

    #[test]
    fn a_clone_shares_the_document_and_the_extras() {
        let r = req(json!({
            "model": "m",
            "document": { "document_url": PDF },
            "document_annotation_format": { "type": "json_schema" }
        }));
        let mut copy = r.clone();
        "upstream-id".clone_into(&mut copy.model);
        assert!(std::ptr::eq(
            r.document.as_value(),
            copy.document.as_value()
        ));
        assert!(Arc::ptr_eq(&r.extra, &copy.extra));
        // Equality and serialization see the shared values.
        assert_eq!(copy.document, r.document);
        let wire = serde_json::to_value(&copy).unwrap();
        assert_eq!(wire["model"], "upstream-id");
        assert_eq!(wire["document"]["document_url"], PDF);
        assert_eq!(wire["document_annotation_format"]["type"], "json_schema");
    }

    #[test]
    fn field_types_are_checked_at_parse() {
        for body in [
            json!({ "model": 3 }),
            json!({ "model": "m", "pages": [0, -1] }),
            json!({ "model": "m", "pages": [0.5] }),
            json!({ "model": "m", "pages": [] }),
            json!({ "model": "m", "pages": "first-three" }),
            json!({ "model": "m", "pages": "3-1" }),
            json!({ "model": "m", "pages": "1,,2" }),
            json!({ "model": "m", "pages": "-1" }),
            json!({ "model": "m", "pages": true }),
            json!({ "model": "m", "include_image_base64": "yes" }),
            json!({ "model": "m", "image_limit": -2 }),
            json!({ "model": "m", "stream": "true" }),
            json!(["not", "an", "object"]),
        ] {
            let err = OcrRequest::from_json(body.clone()).unwrap_err();
            assert_eq!(err.code(), "LM-1001", "{body}");
        }
    }

    #[test]
    fn page_lists_and_range_strings_normalise_alike() {
        let list = PageSelection::parse(json!([4, 0, 2, 3, 3])).unwrap();
        let text = PageSelection::parse(json!(" 0 , 2-4 ")).unwrap();
        assert_eq!(list.ranges(), &[(0, 0), (2, 4)]);
        assert_eq!(text.ranges(), list.ranges());
        assert_eq!(list.count(), 4);
        assert_eq!(text.indexes().collect::<Vec<_>>(), vec![0, 2, 3, 4]);
        // Kept as sent.
        assert_eq!(text.as_value(), &json!(" 0 , 2-4 "));
        assert_eq!(list.as_value(), &json!([4, 0, 2, 3, 3]));
        // Adjacent and overlapping ranges merge.
        let merged = PageSelection::parse(json!("0-2,3,2-5,9")).unwrap();
        assert_eq!(merged.ranges(), &[(0, 5), (9, 9)]);
        assert_eq!(merged.count(), 7);
        // A huge range is counted, never expanded.
        let wide = PageSelection::parse(json!("0-4000000000")).unwrap();
        assert_eq!(wide.count(), 4_000_000_001);
        assert_eq!(
            PageSelection::from_indexes(&[1, 2]).unwrap().as_value(),
            &json!([1, 2])
        );
    }

    #[test]
    fn image_url_takes_a_string_or_an_object() {
        for document in [
            json!({ "type": "image_url", "image_url": PNG }),
            json!({ "type": "image_url", "image_url": { "url": PNG } }),
            json!({ "image_url": { "url": PNG } }),
        ] {
            let r = req(json!({ "model": "m", "document": document }));
            r.validate().unwrap();
            assert!(r.is_image());
            assert_eq!(r.source().unwrap().url, PNG);
        }
    }

    #[test]
    fn data_uris_give_media_type_and_size_without_decoding() {
        let inline = InlineDocument::parse(PNG).unwrap();
        assert_eq!(inline.media_type, "image/png");
        assert_eq!(
            inline.decoded_len(),
            u64::try_from(inline.decode().unwrap().len()).unwrap()
        );
        for (payload, len) in [("QQ==", 1), ("QUI=", 2), ("QUJD", 3), ("QUJDRA", 4)] {
            let url = format!("data:text/plain;base64,{payload}");
            assert_eq!(
                InlineDocument::parse(&url).unwrap().decoded_len(),
                len,
                "{payload}"
            );
        }
        let with_params =
            InlineDocument::parse("DATA:application/pdf;name=a.pdf;base64,JVBE").unwrap();
        assert_eq!(with_params.media_type, "application/pdf");
        assert!(InlineDocument::parse("data:image/png;base64,").is_none());
        assert!(InlineDocument::parse("https://x/a.png").is_none());
        let bad = InlineDocument::parse("data:image/png;base64,!!!!").unwrap();
        assert_eq!(bad.decode().unwrap_err().code(), "LM-1001");
    }

    #[test]
    fn expected_pages_follow_d10() {
        assert_eq!(req(image()).expected_pages(), 1);
        let pdf = |pages: Value, url: &str| {
            let mut body = json!({ "model": "m", "document": { "document_url": url } });
            if !pages.is_null() {
                body["pages"] = pages;
            }
            req(body).expected_pages()
        };
        assert_eq!(pdf(json!([0, 2]), PDF), 2);
        assert_eq!(pdf(json!("0-9"), PDF), 10);
        assert_eq!(pdf(Value::Null, PDF), 1);
        assert_eq!(pdf(Value::Null, "https://example.com/a.pdf"), 1);
        // 250 KB of PDF: three pages at 100 KB a page.
        let big = format!(
            "data:application/pdf;base64,{}",
            "A".repeat(250 * 1024 * 4 / 3)
        );
        assert_eq!(pdf(Value::Null, &big), 3);
    }

    #[test]
    fn debug_never_prints_the_document_its_url_or_extra_values() {
        let signed = "https://docs.example.com/a.pdf?sig=SECRET";
        for body in [
            image(),
            json!({
                "model": "m",
                "document": { "document_url": signed },
                "document_annotation_prompt": "PRIVATE PROMPT"
            }),
        ] {
            let r = req(body);
            let shown = format!("{r:?} {:?}", r.source().unwrap());
            assert!(!shown.contains("iVBORw0KGgo"), "{shown}");
            assert!(!shown.contains("SECRET"), "{shown}");
            assert!(!shown.contains("PRIVATE"), "{shown}");
        }
        let shown = format!("{:?}", req(image()));
        assert!(
            shown.contains("image/png") && shown.contains("bytes"),
            "{shown}"
        );
    }

    #[test]
    fn a_page_limit_caps_the_reservation() {
        let pdf = req(json!({
            "model": "m",
            "document": { "document_url": PDF },
            "pages": [0, 1, 2, 3, 4]
        }));
        assert_eq!(OcrInputSupport::ANY.expected_pages(&pdf), 5);
        let one = OcrInputSupport::new(true, false).with_max_pages(1);
        assert_eq!(one.expected_pages(&pdf), 1);
        assert_eq!(one.expected_pages(&req(image())), 1);
        assert_eq!(
            OcrInputSupport::new(true, true)
                .with_max_pages(0)
                .expected_pages(&pdf),
            1
        );
    }

    #[test]
    fn a_remote_document_reserves_the_unknown_length_unless_pages_are_named() {
        let remote = "https://example.com/a.pdf";
        let whole = req(json!({ "model": "m", "document": { "document_url": remote } }));
        assert_eq!(whole.reserved_pages(50), 50);
        assert_eq!(whole.expected_pages(), 1, "what is known, for a settlement");
        let named = req(json!({
            "model": "m", "document": { "document_url": remote }, "pages": "0-9"
        }));
        assert_eq!(named.reserved_pages(50), 10);
        let image = req(json!({
            "model": "m", "document": { "image_url": "https://example.com/a.png" }
        }));
        assert_eq!(image.reserved_pages(50), 1);
        let inline = req(json!({ "model": "m", "document": { "document_url": PDF } }));
        assert_eq!(inline.reserved_pages(50), inline.expected_pages());
        let one = OcrInputSupport::ANY.with_max_pages(1);
        assert_eq!(one.reserved_pages(&whole, 50), 1);
    }

    #[test]
    fn a_target_may_take_some_image_types_only() {
        let converse = OcrInputSupport::new(false, false).with_image_types(&["image/png"]);
        assert!(converse.refusal(&req(image()), "m", "p").is_none());
        let tiff = req(json!({
            "model": "m",
            "document": { "type": "image_url", "image_url": "data:image/tiff;base64,SUkqAA==" }
        }));
        let err = converse.refusal(&tiff, "m", "p").expect("refused");
        assert_eq!(err.code(), "LM-1001");
        assert!(err.to_string().contains("image/tiff"), "{err}");
        let odd = req(json!({
            "model": "m",
            "document": { "type": "image_url", "image_url": "data:image/x-private;base64,QQ==" }
        }));
        let err = converse.refusal(&odd, "m", "p").expect("refused");
        assert!(!err.to_string().contains("x-private"), "{err}");
        // A target with no list takes any image type.
        assert!(OcrInputSupport::new(false, false)
            .refusal(&tiff, "m", "p")
            .is_none());
    }

    #[test]
    fn debug_names_known_media_types_only() {
        let shown = |url: &str| {
            let r = req(json!({ "model": "m", "document": { "document_url": url } }));
            format!("{r:?} {:?}", r.inline().unwrap())
        };
        let private = shown("data:private note;base64,QQ==");
        assert!(!private.contains("private note"), "{private}");
        assert!(private.contains("unknown"), "{private}");
        let odd = shown("data:application/x-secret-project-name;base64,QQ==");
        assert!(!odd.contains("secret-project"), "{odd}");
        let pdf = shown("data:Application/PDF;base64,QQ==");
        assert!(pdf.contains("application/pdf"), "{pdf}");
        assert_eq!(shown_media_type("image/PNG"), "image/png");
        assert_eq!(shown_media_type("image/a b"), "unknown");
    }

    #[test]
    fn usage_info_debug_shows_the_counts_only() {
        let info: OcrUsageInfo = serde_json::from_value(json!({
            "pages_processed": 2,
            "doc_size_bytes": 10,
            "note": "SECRET UPSTREAM NOTE"
        }))
        .unwrap();
        let shown = format!("{info:?}");
        assert!(!shown.contains("SECRET"), "{shown}");
        assert!(!shown.contains("note"), "{shown}");
        assert!(shown.contains("pages_processed: 2"), "{shown}");
        // The response keeps the extra field.
        assert_eq!(
            serde_json::to_value(&info).unwrap()["note"],
            "SECRET UPSTREAM NOTE"
        );
    }

    #[test]
    fn the_response_passes_unknown_fields_through_and_hides_text_in_debug() {
        let raw = json!({
            "model": "mistral-ocr-latest",
            "pages": [{
                "index": 0,
                "markdown": "SECRET TEXT",
                "images": [],
                "dimensions": { "dpi": 200, "height": 10, "width": 10 },
                "tables": [{ "id": "t" }]
            }],
            "usage_info": { "pages_processed": 1, "doc_size_bytes": 12 },
            "document_annotation": null
        });
        let resp: OcrResponse = serde_json::from_value(raw).unwrap();
        assert_eq!(resp.pages_counted(), 1);
        let back = serde_json::to_value(&resp).unwrap();
        assert_eq!(back["pages"][0]["tables"], json!([{ "id": "t" }]));
        assert!(back["pages"][0].get("truncated").is_none());
        assert!(back
            .as_object()
            .unwrap()
            .contains_key("document_annotation"));
        assert!(!format!("{resp:?}").contains("SECRET"));

        let mut page = OcrPage::new(3, "x");
        page.truncated = true;
        let v = serde_json::to_value(&page).unwrap();
        assert_eq!(v["truncated"], true);
        assert_eq!(v["dimensions"], Value::Null);
        assert_eq!(v["images"], json!([]));
    }

    #[test]
    fn pages_counted_falls_back_to_the_pages_returned() {
        let resp = OcrResponse {
            model: String::new(),
            pages: vec![OcrPage::new(0, "a"), OcrPage::new(1, "b")],
            usage_info: OcrUsageInfo::default(),
            usage: None,
            extra: Map::new(),
        };
        assert_eq!(resp.pages_counted(), 2);
    }

    #[test]
    fn an_ocr_prompt_is_checked_and_never_shown() {
        let prompt = OcrPrompt::new("SECRET PROMPT");
        assert_eq!(prompt.problem(), None);
        assert!(!format!("{prompt:?}").contains("SECRET"));
        assert_eq!(
            serde_json::to_value(&prompt).unwrap(),
            json!("SECRET PROMPT")
        );
        assert!(OcrPrompt::new(" \n ").problem().is_some());
        let big = OcrPrompt::new("x".repeat(MAX_OCR_PROMPT_BYTES + 1));
        let problem = big.problem().unwrap();
        assert!(
            problem.contains("32 KiB") && !problem.contains("xxx"),
            "{problem}"
        );
        assert_eq!(
            OcrPrompt::new("x".repeat(MAX_OCR_PROMPT_BYTES)).problem(),
            None
        );
    }

    #[test]
    fn input_support_refuses_documents_and_remote_urls_it_cannot_take() {
        let pdf = req(json!({ "model": "m", "document": { "document_url": PDF } }));
        let remote = req(json!({ "model": "m", "document": { "image_url": "https://x/a.png" } }));
        let images_inline = OcrInputSupport::new(false, false);
        assert_eq!(
            images_inline.refusal(&pdf, "m", "p").unwrap().code(),
            "LM-1001"
        );
        assert_eq!(
            images_inline.refusal(&remote, "m", "p").unwrap().code(),
            "LM-2004"
        );
        assert!(images_inline.refusal(&req(image()), "m", "p").is_none());
        assert!(OcrInputSupport::ANY.refusal(&pdf, "m", "p").is_none());
        assert!(OcrInputSupport::ANY.refusal(&remote, "m", "p").is_none());
    }
}
