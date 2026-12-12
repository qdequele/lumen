//! Chat-backed OCR (ADR 027, D6 and D7).
//!
//! On every provider kind with a chat route other than `mistral` (served
//! natively), a model whose capabilities include `ocr` is served by
//! [`ChatOcrProvider`]: one chat call on the kind's own [`ChatProvider`],
//! carrying ONE user message with two parts, the page image (the request's
//! `data:` URI or remote URL, as sent) then the model's prompt, at
//! temperature 0 and the model's `ocr_max_tokens`. The request is built as
//! the gateway builds one from a client body, so each chat provider applies
//! its own translation (OpenAI-format kinds, Anthropic, Gemini, Bedrock,
//! Ollama, ...).
//!
//! The reply's text is the page's Markdown, with one surrounding code fence
//! removed; a reply cut at the token limit marks the page `truncated`. Such
//! a model takes one image per request: a `document_url` (a PDF) is refused
//! before any upstream call, and so is a remote URL when the chat provider
//! cannot fetch one ([`OcrInputSupport`]). A request's `pages` and the
//! Mistral-only fields are not used (D5).
//!
//! The prompt, the image and the reply are never logged: the chat request
//! and response are never formatted here, and errors are the chat
//! provider's own, through [`ocr_upstream_call`] (D13, D15).

use async_trait::async_trait;
use lumen_core::{
    ChatProvider, ChatRequest, ChatResponse, OcrInputSupport, OcrPage, OcrPrompt, OcrProvider,
    OcrRequest, OcrResponse, OcrUsage, OcrUsageInfo, ProviderError,
};
use serde_json::{json, Map};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use crate::ocr::ocr_upstream_call;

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

/// A chat-backed OCR model's settings: its `ocr_prompt` (the built-in
/// [`DEFAULT_OCR_PROMPT`] when `None`) and its `ocr_max_tokens`. `Debug`
/// shows the prompt's length only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatOcrConfig {
    /// The operator's prompt, if the model sets one.
    pub prompt: Option<OcrPrompt>,
    /// The output-token cap of the call.
    pub max_tokens: u32,
}

impl Default for ChatOcrConfig {
    fn default() -> Self {
        Self {
            prompt: None,
            max_tokens: DEFAULT_OCR_MAX_TOKENS,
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
    /// prompt), temperature 0, the model's token cap, not streamed. Built
    /// from JSON as a client body is, so every chat provider reads it as it
    /// reads a client's request.
    fn chat_request(&self, req: &OcrRequest) -> Result<ChatRequest, ProviderError> {
        let source = req.source().ok_or_else(|| {
            // Unreachable: the server validates the request first.
            ProviderError::Translation("the OCR document is not a valid image".to_owned())
        })?;
        let body = json!({
            "model": req.model,
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "image_url", "image_url": { "url": source.url } },
                    { "type": "text", "text": self.config.prompt_text() }
                ]
            }],
            "temperature": 0,
            "max_tokens": self.config.max_tokens,
            "stream": false
        });
        // A parse error names its position, never the content.
        serde_json::from_value(body).map_err(|e| {
            ProviderError::Translation(format!(
                "chat-backed OCR request ({:?} error)",
                e.classify()
            ))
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
        // D13 and D15: upstream messages logged cut before any URL or
        // `data:` URI, and an image the upstream refuses is the client's.
        let response = ocr_upstream_call(self.chat.chat(chat_req, cancel)).await?;
        Ok(page_from_reply(response, doc_size_bytes))
    }

    fn ocr_provider_name(&self) -> &str {
        &self.provider_name
    }

    fn ocr_input(&self) -> OcrInputSupport {
        // Images only (D6); remote image URLs when the chat provider takes
        // them (D3).
        OcrInputSupport::new(false, self.chat.accepts_remote_image_url())
    }
}

/// The OCR answer for a chat reply: one page holding the reply's text (one
/// surrounding fence removed), `truncated` when the reply stopped at the
/// token limit (D7), and the upstream's token usage when it reported any.
fn page_from_reply(response: ChatResponse, doc_size_bytes: Option<u64>) -> OcrResponse {
    let choice = response.choices.into_iter().next();
    let truncated = choice
        .as_ref()
        .and_then(|c| c.finish_reason.as_deref())
        .is_some_and(|reason| reason == "length");
    let text = choice
        .and_then(|c| c.message.content)
        .map(|content| content.text().into_owned())
        .unwrap_or_default();
    let mut page = OcrPage::new(0, strip_fence(&text));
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
    OcrResponse {
        model: response.model,
        pages: vec![page],
        usage_info: OcrUsageInfo {
            pages_processed: 1,
            doc_size_bytes,
            extra: Map::new(),
        },
        usage,
        extra: Map::new(),
    }
}

/// The reply without ONE code fence around all of it (three backticks and
/// an optional `markdown` or `md` info string), trimmed. A reply that holds
/// a fenced block among other text, or more than one block, is only trimmed.
fn strip_fence(reply: &str) -> String {
    let trimmed = reply.trim();
    let unfenced = (|| {
        let rest = trimmed.strip_prefix("```")?;
        let (info, body) = rest.split_once('\n')?;
        let info = info.trim();
        if !(info.is_empty()
            || info.eq_ignore_ascii_case("markdown")
            || info.eq_ignore_ascii_case("md"))
        {
            return None;
        }
        let body = body.trim_end().strip_suffix("```")?;
        // A fence inside means the reply is not one fenced block.
        if body
            .lines()
            .any(|line| line.trim_start().starts_with("```"))
        {
            return None;
        }
        Some(body.trim())
    })();
    unfenced.unwrap_or(trimmed).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_fence_removes_one_whole_fence_only() {
        assert_eq!(strip_fence("```\na\n```"), "a");
        assert_eq!(strip_fence("```Markdown\n# a\n\nb\n```\n"), "# a\n\nb");
        assert_eq!(strip_fence("``` md \na\n```"), "a");
        assert_eq!(
            strip_fence("```python\nprint(1)\n```"),
            "```python\nprint(1)\n```"
        );
        assert_eq!(strip_fence("```\nunterminated"), "```\nunterminated");
        assert_eq!(strip_fence("```a```"), "```a```");
        assert_eq!(strip_fence("```\n```"), "");
        assert_eq!(strip_fence("  plain  "), "plain");
    }

    #[test]
    fn the_default_prompt_is_used_when_the_model_sets_none() {
        assert_eq!(ChatOcrConfig::default().prompt_text(), DEFAULT_OCR_PROMPT);
        let config = ChatOcrConfig {
            prompt: Some(OcrPrompt::new("mine")),
            max_tokens: 1,
        };
        assert_eq!(config.prompt_text(), "mine");
        assert!(DEFAULT_OCR_PROMPT.starts_with("Transcribe the document page"));
        assert!(DEFAULT_OCR_PROMPT.ends_with("output nothing."));
        assert!(!DEFAULT_OCR_PROMPT.contains("  "));
    }
}
