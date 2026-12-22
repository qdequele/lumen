//! Chat-backed OCR (ADR 027, D6 and D7).
//!
//! On every provider kind with a chat route other than `mistral` (served
//! natively), a model whose capabilities include `ocr` is served by
//! [`ChatOcrProvider`]: one chat call on the kind's own [`ChatProvider`],
//! carrying ONE user message with two parts, the page image (the request's
//! remote URL as sent, or its `data:` URI in canonical form) then the
//! model's prompt, with the model's token cap (`max_completion_tokens` on
//! the `openai` and `azure` kinds, `max_tokens` elsewhere) and a temperature
//! only when the model sets `ocr_temperature`. The [`ChatRequest`] is built
//! directly (the image is copied once), and each chat provider applies its
//! own translation (OpenAI-format kinds, Anthropic, Gemini, Bedrock,
//! Ollama, ...).
//!
//! Only a real image reaches the chat provider: an inline document must be
//! a base64 `data:` URI whose media type is `image/...`; it is sent as
//! `data:image/<subtype>;base64,<payload>` (lowercase scheme and type, no
//! other parameter), and any other media type is refused before any call
//! (`LM-1001`), so a chat provider never answers from the prompt alone.
//!
//! The reply's text is the page's Markdown, with one surrounding code fence
//! removed; a reply cut at the token limit marks the page `truncated`. A
//! reply the upstream filtered or refused is the content-filter error of
//! chat (`LM-2013`), never an empty page. Such a model takes one image per
//! request: a `document_url` (a PDF) is refused before any upstream call,
//! and so is a remote URL when the chat provider cannot fetch one
//! ([`OcrInputSupport`]). A request's `pages` and the Mistral-only fields
//! are not used (D5).
//!
//! The gateway writes this request (prompt, token cap), so an upstream 400
//! keeps the class chat gives it (502 `LM-3003`, or a context-length or
//! content-filter error), never the document refusal of the native OCR
//! routes (D15). The prompt, the image and the reply are never logged: the
//! chat request and response are never formatted here, and upstream
//! details are logged cut at the first URL or `data:` URI
//! ([`ocr_log_cuts`], D13).

use async_trait::async_trait;
use lumen_core::{
    ChatMessage, ChatProvider, ChatRequest, ChatResponse, ContentPart, ImageUrl, MessageContent,
    OcrInputSupport, OcrPage, OcrPrompt, OcrProvider, OcrRequest, OcrResponse, OcrUsage,
    OcrUsageInfo, ProviderError,
};
use serde_json::{Map, Value};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use crate::kind::ProviderKind;
use crate::ocr::ocr_log_cuts;

/// The prompt a chat-backed OCR model gets when it sets no `ocr_prompt`
/// (ADR 027, D6): a faithful GitHub-Flavored Markdown transcription, suited
/// to general vision models. A dedicated OCR model needs the prompt of its
/// model card.
pub const DEFAULT_OCR_PROMPT: &str = "Transcribe the document page in the image into \
GitHub-Flavored Markdown. Reproduce all visible text faithfully and in reading order (respect \
columns). Use Markdown headings for titles, lists for lists and pipe tables for tables. Do not \
summarize, translate, correct or comment. Do not describe images or add text that is not on the \
page. Output only the Markdown, without code fences. If the page has no text, output nothing.";

/// The output-token cap of a chat-backed OCR call when the model sets no
/// `ocr_max_tokens` (ADR 027, D7).
pub const DEFAULT_OCR_MAX_TOKENS: u32 = 8192;

/// The largest `ocr_max_tokens` a model may set (ADR 027, D7).
pub const MAX_OCR_MAX_TOKENS: u32 = 65_536;

/// The request field carrying a chat-backed OCR call's token cap (ADR 027,
/// D7): `max_completion_tokens` for the `openai` and `azure` kinds (current
/// OpenAI models refuse `max_tokens`), `max_tokens` for every other kind.
/// Translating providers read either through
/// [`ChatRequest::effective_max_tokens`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TokenCapField {
    /// `max_tokens`.
    #[default]
    MaxTokens,
    /// `max_completion_tokens`.
    MaxCompletionTokens,
}

impl TokenCapField {
    /// The field a provider of `kind` gets.
    #[must_use]
    pub const fn for_kind(kind: ProviderKind) -> Self {
        match kind {
            ProviderKind::Openai | ProviderKind::Azure => Self::MaxCompletionTokens,
            _ => Self::MaxTokens,
        }
    }
}

/// A chat-backed OCR model's settings: its `ocr_prompt` (the built-in
/// [`DEFAULT_OCR_PROMPT`] when `None`), its `ocr_max_tokens`, its
/// `ocr_temperature` (none sent when `None`) and the field the cap goes in
/// (the provider kind's). `Debug` shows the prompt's length only.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatOcrConfig {
    /// The operator's prompt, if the model sets one.
    pub prompt: Option<OcrPrompt>,
    /// The output-token cap of the call.
    pub max_tokens: u32,
    /// The sampling temperature, if the model sets one.
    pub temperature: Option<f32>,
    /// The request field carrying the cap.
    pub token_field: TokenCapField,
}

impl Default for ChatOcrConfig {
    fn default() -> Self {
        Self {
            prompt: None,
            max_tokens: DEFAULT_OCR_MAX_TOKENS,
            temperature: None,
            token_field: TokenCapField::MaxTokens,
        }
    }
}

impl ChatOcrConfig {
    /// The prompt sent: the model's, else the built-in default.
    #[must_use]
    pub fn prompt_text(&self) -> &str {
        self.prompt
            .as_ref()
            .map_or(DEFAULT_OCR_PROMPT, OcrPrompt::as_str)
    }
}

/// OCR served by a chat provider (ADR 027, D6): one instance per model, as
/// the prompt and the token cap are the model's.
pub struct ChatOcrProvider {
    chat: Arc<dyn ChatProvider>,
    provider_name: String,
    config: Arc<ChatOcrConfig>,
}

/// Never prints the prompt.
impl std::fmt::Debug for ChatOcrProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatOcrProvider")
            .field("provider_name", &self.provider_name)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl ChatOcrProvider {
    /// OCR through `chat` (the provider kind's chat implementation, already
    /// keyed), attributed to `provider_name`, with the model's `config`.
    #[must_use]
    pub fn new(
        chat: Arc<dyn ChatProvider>,
        provider_name: impl Into<String>,
        config: impl Into<Arc<ChatOcrConfig>>,
    ) -> Self {
        Self {
            chat,
            provider_name: provider_name.into(),
            config: config.into(),
        }
    }

    /// The chat request for `req`: one user message (the image, then the
    /// prompt), the model's token cap in its kind's field, the model's
    /// temperature if it sets one, not streamed. The image URL is copied
    /// once, into the message.
    ///
    /// # Errors
    /// `UnsupportedInput` (`LM-1001`) for an inline document that is not an
    /// image.
    fn chat_request(&self, req: &OcrRequest) -> Result<ChatRequest, ProviderError> {
        let source = req.source().ok_or_else(|| {
            // Unreachable: the server validates the request first.
            ProviderError::Translation("the OCR document is not a valid image".to_owned())
        })?;
        let url = if source.is_inline() {
            canonical_image_uri(source.url, &self.provider_name)?
        } else {
            source.url.to_owned()
        };
        let image = ContentPart {
            kind: "image_url".to_owned(),
            text: None,
            image_url: Some(ImageUrl {
                url,
                detail: image_detail(req),
            }),
            extra: Map::new(),
        };
        let prompt = ContentPart {
            kind: "text".to_owned(),
            text: Some(self.config.prompt_text().to_owned()),
            image_url: None,
            extra: Map::new(),
        };
        let mut extra = Map::new();
        let max_tokens = match self.config.token_field {
            TokenCapField::MaxTokens => Some(self.config.max_tokens),
            TokenCapField::MaxCompletionTokens => {
                extra.insert(
                    "max_completion_tokens".to_owned(),
                    Value::from(self.config.max_tokens),
                );
                None
            }
        };
        Ok(ChatRequest {
            model: req.model.clone(),
            messages: vec![ChatMessage {
                role: "user".to_owned(),
                content: Some(MessageContent::Parts(vec![image, prompt])),
                name: None,
                extra: Map::new(),
            }],
            temperature: self.config.temperature,
            top_p: None,
            max_tokens,
            n: None,
            stop: None,
            stream: false,
            extra,
        })
    }
}

#[async_trait]
impl OcrProvider for ChatOcrProvider {
    async fn ocr(
        &self,
        req: OcrRequest,
        cancel: CancellationToken,
    ) -> Result<OcrResponse, ProviderError> {
        let chat_req = self.chat_request(&req)?;
        let doc_size_bytes = req.inline().map(|inline| inline.decoded_len());
        drop(req);
        // D13: upstream messages logged cut before any URL or `data:` URI.
        // D15 does not apply: the gateway wrote this request, so an upstream
        // 400 keeps the class chat gives it.
        let response = ocr_log_cuts(self.chat.chat(chat_req, cancel)).await?;
        page_from_reply(response, doc_size_bytes, &self.provider_name)
    }

    fn ocr_provider_name(&self) -> &str {
        &self.provider_name
    }

    fn ocr_input(&self) -> OcrInputSupport {
        // Images only (D6); remote image URLs when the chat provider takes
        // them (D3); the image types the chat provider can send (D12).
        let input = OcrInputSupport::new(false, self.chat.accepts_remote_image_url());
        match self.chat.inline_image_types() {
            Some(types) => input.with_image_types(types),
            None => input,
        }
    }
}

/// The longest media type named in a refusal.
const MAX_MEDIA_TYPE_CHARS: usize = 100;

/// A client's media type fit to name in an error: a token of letters,
/// digits and `/ + . - _` of at most [`MAX_MEDIA_TYPE_CHARS`] characters,
/// lowercased, else `unknown`. Never any of the document's data.
fn shown_media_type(media_type: &str) -> String {
    let ok = !media_type.is_empty()
        && media_type.len() <= MAX_MEDIA_TYPE_CHARS
        && media_type
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'+' | b'.' | b'-' | b'_'));
    if ok {
        media_type.to_ascii_lowercase()
    } else {
        "unknown".to_owned()
    }
}

/// The canonical form of an inline image, `data:image/<subtype>;base64,`
/// followed by the payload as sent (never decoded): lowercase scheme and
/// media type, no parameter but `base64`. The URI is copied once (as is, or
/// rebuilt when it was not canonical).
///
/// # Errors
/// `UnsupportedInput` (`LM-1001`) naming the media type when it is not
/// `image/<subtype>`, or when the URI is not a base64 `data:` URI.
fn canonical_image_uri(url: &str, provider: &str) -> Result<String, ProviderError> {
    let refuse = |what: String| ProviderError::UnsupportedInput {
        provider: provider.to_owned(),
        reason: format!(
            "{what} as an OCR image: a chat-backed OCR model takes a base64 \
             `data:image/...` URI (or a remote image URL)"
        ),
    };
    let not_base64 = || refuse("a document that is not a base64 `data:` URI".to_owned());
    let rest = url
        .get(..5)
        .filter(|scheme| scheme.eq_ignore_ascii_case("data:"))
        .and_then(|_| url.get(5..))
        .ok_or_else(not_base64)?;
    let (meta, payload) = rest.split_once(',').ok_or_else(not_base64)?;
    let mut params = meta.split(';');
    let media_type = params.next().unwrap_or_default().trim();
    let mut base64 = false;
    let mut canonical = true;
    for param in params {
        if param.trim().eq_ignore_ascii_case("base64") {
            base64 = true;
            canonical &= param == "base64";
        } else {
            canonical = false;
        }
    }
    if !base64 || payload.is_empty() {
        return Err(not_base64());
    }
    let subtype = media_type
        .split_once('/')
        .filter(|(top, sub)| top.eq_ignore_ascii_case("image") && is_restricted_name(sub))
        .map(|(_, sub)| sub);
    let Some(subtype) = subtype else {
        return Err(refuse(format!(
            "a document of media type {}",
            shown_media_type(media_type)
        )));
    };
    canonical &= url.starts_with("data:")
        && media_type.bytes().all(|b| !b.is_ascii_uppercase())
        && meta == format!("{media_type};base64");
    if canonical {
        return Ok(url.to_owned());
    }
    let subtype = subtype.to_ascii_lowercase();
    let mut out = String::with_capacity(payload.len() + subtype.len() + 20);
    out.push_str("data:image/");
    out.push_str(&subtype);
    out.push_str(";base64,");
    out.push_str(payload);
    Ok(out)
}

/// Whether `name` is an RFC 6838 restricted name (a media subtype): 1 to
/// 127 characters, the first a letter or digit, the rest letters, digits
/// or `! # $ & - ^ _ . +`. No space, slash, quote or parameter.
fn is_restricted_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.len() <= 127
        && bytes.iter().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#' | b'$' | b'&' | b'-' | b'^' | b'_' | b'.' | b'+'
                )
        })
}

/// The client's `detail` on an `image_url` object (`low`, `high`, `auto`),
/// forwarded to the chat provider.
fn image_detail(req: &OcrRequest) -> Option<String> {
    req.document
        .as_value()
        .get("image_url")
        .and_then(|image| image.get("detail"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Finish reasons of a reply the upstream filtered or refused.
const FILTERED_FINISH_REASONS: [&str; 2] = ["content_filter", "refusal"];

/// The OCR answer for a chat reply: one page holding the reply's text (one
/// surrounding fence removed), `truncated` when the reply stopped at the
/// token limit (D7), and the upstream's token usage when it reported any.
///
/// # Errors
/// `ContentFiltered` (`LM-2013`) when the upstream filtered the reply
/// (`finish_reason` `content_filter` or `refusal`) or refused it (no content
/// and a `refusal`), and a shape error (`LM-3002`) when the reply has no
/// choice: never an empty page.
fn page_from_reply(
    response: ChatResponse,
    doc_size_bytes: Option<u64>,
    provider: &str,
) -> Result<OcrResponse, ProviderError> {
    // A reply with no choice carries no result: a shape error, never a
    // blank page that is counted and billed. A choice with empty content
    // that stopped normally is a blank page.
    let Some(choice) = response.choices.into_iter().next() else {
        return Err(ProviderError::Translation(format!(
            "{provider} chat reply to an OCR call has no choice"
        )));
    };
    let finish_reason = choice.finish_reason.as_deref();
    let filtered = finish_reason.is_some_and(|reason| FILTERED_FINISH_REASONS.contains(&reason));
    let truncated = finish_reason == Some("length");
    let message = choice.message;
    let text = message
        .content
        .as_ref()
        .map(|content| content.text().into_owned())
        .unwrap_or_default();
    let refused = text.trim().is_empty()
        && message
            .extra
            .get("refusal")
            .is_some_and(|refusal| !refusal.is_null());
    if filtered || refused {
        // The reply was answered and billed: its reported tokens are settled
        // although the client gets an error (ADR 030).
        if let Some(u) = response.usage.filter(|u| u.estimated != Some(true)) {
            lumen_core::attempt::note_refused_usage(
                u64::from(u.prompt_tokens),
                u64::from(u.completion_tokens),
            );
        }
        return Err(ProviderError::ContentFiltered {
            provider: provider.to_owned(),
            status: 400,
        });
    }
    let mut page = OcrPage::new(0, strip_fence(&text, truncated));
    page.truncated = truncated;
    let usage = response.usage.and_then(|u| {
        let (prompt, completion) = (u64::from(u.prompt_tokens), u64::from(u.completion_tokens));
        // Counts the chat provider estimated itself are left for the
        // gateway to estimate and flag (ADR 003).
        (u.estimated != Some(true) && (prompt > 0 || completion > 0)).then(|| OcrUsage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: prompt.saturating_add(completion),
            pages: 1,
            estimated: None,
        })
    });
    Ok(OcrResponse {
        model: response.model,
        pages: vec![page],
        usage_info: OcrUsageInfo {
            pages_processed: 1,
            doc_size_bytes,
            extra: Map::new(),
        },
        usage,
        extra: Map::new(),
    })
}

/// A fence opening line: three or more backticks or tildes, then an
/// optional `markdown` or `md` info string. The fence's character and
/// length, or `None` for any other line.
fn opening_fence(line: &str) -> Option<(char, usize)> {
    let line = line.trim();
    let fence = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let len = line.chars().take_while(|&c| c == fence).count();
    if len < 3 {
        return None;
    }
    let info = line[len..].trim();
    (info.is_empty() || info.eq_ignore_ascii_case("markdown") || info.eq_ignore_ascii_case("md"))
        .then_some((fence, len))
}

/// Whether `line` closes a fence of `fence` and at least `len` characters.
fn is_closing_fence(line: &str, fence: char, len: usize) -> bool {
    let line = line.trim();
    line.chars().count() >= len && line.chars().all(|c| c == fence)
}

/// The reply without ONE code fence around all of it (three or more
/// backticks or tildes and an optional `markdown` or `md` info string),
/// trimmed. A reply that holds a fenced block among other text, or more than
/// one block, is only trimmed. A `truncated` reply that opens with a fence
/// and never closes it loses its opening fence line.
fn strip_fence(reply: &str, truncated: bool) -> String {
    let trimmed = reply.trim();
    let unfenced = (|| {
        let (first, body) = trimmed.split_once('\n').unwrap_or((trimmed, ""));
        let (fence, len) = opening_fence(first)?;
        let mut lines: Vec<&str> = body.lines().collect();
        let closed = lines
            .last()
            .is_some_and(|last| is_closing_fence(last, fence, len));
        if closed {
            lines.pop();
        } else if !truncated {
            return None;
        }
        // A fence of the same kind inside means the reply is not one fenced
        // block (or, cut short, that it closed and went on).
        // Only a line that could close the block counts: a fence of the
        // same character, at least as long, with nothing after it. An inner
        // opening fence such as "```note" is content of the outer block.
        if lines.iter().any(|line| is_closing_fence(line, fence, len)) {
            return None;
        }
        Some(lines.join("\n").trim().to_owned())
    })();
    unfenced.unwrap_or_else(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_fence_removes_one_whole_fence_only() {
        assert_eq!(strip_fence("```\na\n```", false), "a");
        assert_eq!(
            strip_fence("```Markdown\n# a\n\nb\n```\n", false),
            "# a\n\nb"
        );
        assert_eq!(strip_fence("``` md \na\n```", false), "a");
        assert_eq!(
            strip_fence("```python\nprint(1)\n```", false),
            "```python\nprint(1)\n```"
        );
        assert_eq!(strip_fence("```\nunterminated", false), "```\nunterminated");
        assert_eq!(strip_fence("```a```", false), "```a```");
        assert_eq!(strip_fence("```\n```", false), "");
        assert_eq!(strip_fence("  plain  ", false), "plain");
        // An inner line that opens a fence with an info string is content,
        // not a closing fence: the outer fence is still removed.
        assert_eq!(
            strip_fence(
                "```markdown
```note
b
```",
                false
            ),
            "```note
b"
        );
        assert_eq!(
            strip_fence(
                "```md
a
```note
",
                true
            ),
            "a
```note"
        );
        // An inner closing fence still means more than one block.
        assert_eq!(
            strip_fence(
                "```md
a
```
b
```",
                false
            ),
            "```md
a
```
b
```"
        );
        assert_eq!(
            strip_fence(
                "~~~
a
~~~~
b
~~~",
                false
            ),
            "~~~
a
~~~~
b
~~~"
        );
    }

    fn reply(choices: &serde_json::Value) -> ChatResponse {
        serde_json::from_value(serde_json::json!({
            "id": "c", "object": "chat.completion", "created": 1, "model": "m",
            "choices": choices.clone()
        }))
        .unwrap()
    }

    #[test]
    fn a_reply_with_no_choice_is_a_shape_error_not_a_billed_page() {
        let err = page_from_reply(reply(&serde_json::json!([])), Some(3), "p").unwrap_err();
        assert!(matches!(err, ProviderError::Translation(_)), "{err:?}");
        // A choice that stopped normally with no text is a blank page.
        let blank = page_from_reply(
            reply(&serde_json::json!([{
                "index": 0,
                "message": { "role": "assistant", "content": null },
                "finish_reason": "stop"
            }])),
            Some(3),
            "p",
        )
        .unwrap();
        assert_eq!(blank.pages.len(), 1);
        assert_eq!(blank.pages[0].markdown, "");
    }

    #[test]
    fn the_cap_field_follows_the_kind() {
        assert_eq!(
            TokenCapField::for_kind(ProviderKind::Openai),
            TokenCapField::MaxCompletionTokens
        );
        assert_eq!(
            TokenCapField::for_kind(ProviderKind::Azure),
            TokenCapField::MaxCompletionTokens
        );
        for kind in [
            ProviderKind::Vllm,
            ProviderKind::Anthropic,
            ProviderKind::Google,
            ProviderKind::Bedrock,
            ProviderKind::Together,
        ] {
            assert_eq!(TokenCapField::for_kind(kind), TokenCapField::MaxTokens);
        }
    }

    #[test]
    fn inline_images_are_made_canonical_without_decoding() {
        let ok = |url: &str| canonical_image_uri(url, "p").unwrap();
        assert_eq!(
            ok("data:image/png;base64,QUJD"),
            "data:image/png;base64,QUJD"
        );
        assert_eq!(
            ok("Data:Image/PNG;BASE64,QUJD"),
            "data:image/png;base64,QUJD"
        );
        assert_eq!(
            ok("data:image/png;charset=utf-8;base64,QUJD"),
            "data:image/png;base64,QUJD"
        );
        assert_eq!(
            ok("data:image/tiff;base64,QUJD"),
            "data:image/tiff;base64,QUJD"
        );
        for bad in [
            "data:application/pdf;base64,QUJD",
            "data:text/plain;base64,QUJD",
            "data:image/;base64,QUJD",
            "data:image;base64,QUJD",
            // Not an RFC 6838 restricted name.
            "data:image/a b;base64,QUJD",
            "data:image/ png;base64,QUJD",
            "data:image/-png;base64,QUJD",
            "data:image/png\";base64,QUJD",
            "data:image/svg/xml;base64,QUJD",
        ] {
            let err = canonical_image_uri(bad, "p").unwrap_err();
            assert!(
                matches!(err, ProviderError::UnsupportedInput { .. }),
                "{bad}: {err:?}"
            );
            assert!(!err.to_string().contains("QUJD"), "{err}");
        }
        assert_eq!(
            ok("data:image/svg+xml;base64,QUJD"),
            "data:image/svg+xml;base64,QUJD"
        );
        assert_eq!(
            ok("data:image/vnd.ms-photo;base64,QUJD"),
            "data:image/vnd.ms-photo;base64,QUJD"
        );
        let long = format!("data:image/{};base64,QUJD", "a".repeat(128));
        assert!(canonical_image_uri(&long, "p").is_err());
        let odd = canonical_image_uri("data:<script>;base64,QUJD", "p").unwrap_err();
        assert!(odd.to_string().contains("unknown"), "{odd}");
    }

    #[test]
    fn the_default_prompt_is_used_when_the_model_sets_none() {
        assert_eq!(ChatOcrConfig::default().prompt_text(), DEFAULT_OCR_PROMPT);
        let config = ChatOcrConfig {
            prompt: Some(OcrPrompt::new("mine")),
            max_tokens: 1,
            ..ChatOcrConfig::default()
        };
        assert_eq!(config.prompt_text(), "mine");
        assert!(DEFAULT_OCR_PROMPT.starts_with("Transcribe the document page"));
        assert!(DEFAULT_OCR_PROMPT.ends_with("output nothing."));
        assert!(!DEFAULT_OCR_PROMPT.contains("  "));
    }
}
