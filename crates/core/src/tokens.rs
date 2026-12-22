//! Cheap local token estimation - the ADR 003 fallback.
//!
//! When an upstream reports usage, that value wins (`estimated = false`) and
//! nothing here runs. When it doesn't (TEI reports nothing; some streams omit
//! usage), these heuristics guarantee the "never a silent zero" promise with
//! an allocation-free, hot-path-safe byte count, honestly flagged
//! `estimated = true`.
//!
//! The heuristic is the classic ~4 bytes per token for natural language and
//! JSON-ish content. It is deliberately crude: its job is honest
//! order-of-magnitude accounting, not billing-grade precision. A per-model
//! accurate tokenizer stays out of v1 (see `docs/backlog.md`).
//!
//! Image parts get their own flat per-image estimate (see
//! [`estimate_image_tokens`]) rather than `0`, per the ADR 003 vision
//! addendum: the gateway never decodes image bytes on the request path, so a
//! true per-dimension tile count is out of reach here and stays a backlog
//! item.

use serde_json::Value;

use crate::chat::{ChatRequest, ChatResponse, MessageContent};
use crate::embed::{EmbedInput, EmbedItem, EmbedRequest};
use crate::rerank::RerankRequest;

/// The heuristic's byte-per-token ratio.
const BYTES_PER_TOKEN: u64 = 4;

/// Fixed per-message overhead (role, separators) in tokens, mirroring the
/// OpenAI chat-format overhead.
const PER_MESSAGE_OVERHEAD: u64 = 4;

/// Flat token cost for an image part sent with `"detail": "low"`. OpenAI's
/// low-detail vision cost is a fixed 85 tokens regardless of resolution, so
/// this value is exact rather than an approximation - no pixel dimensions
/// are needed to reproduce it.
const LOW_DETAIL_IMAGE_TOKENS: u64 = 85;

/// Flat token cost for an image part sent with `"detail": "high"`/`"auto"`,
/// or with no `detail` at all (OpenAI's own default).
///
/// OpenAI's real high-detail formula is `85 + 170 * tiles`, where `tiles` is
/// derived from the image's decoded pixel dimensions (scaled to fit
/// 2048x2048, then to 768px on the shortest side, then tiled in 512x512
/// blocks). This gateway does not decode image bytes on the request path
/// (ADR 003, hot-path rule), so the real dimensions are never available here
/// and a true per-image tile count stays a backlog item (`docs/backlog.md`).
///
/// This constant substitutes a single flat estimate for a mid-size ~1024x1024
/// photo (scales to 768x768 -> a 2x2 grid of tiles: `85 + 4 * 170 = 765`),
/// so a no-usage vision request is no longer silently under-counted to `0`.
/// It is deliberately biased toward "closer to typical" rather than exact.
const DEFAULT_IMAGE_TOKENS: u64 = 765;

/// Estimate the token cost of one image part from its `detail` hint, per the
/// flat per-image heuristic documented on [`LOW_DETAIL_IMAGE_TOKENS`] and
/// [`DEFAULT_IMAGE_TOKENS`]. Never inspects the image bytes themselves.
#[must_use]
pub fn estimate_image_tokens(detail: Option<&str>) -> u64 {
    match detail {
        Some("low") => LOW_DETAIL_IMAGE_TOKENS,
        _ => DEFAULT_IMAGE_TOKENS,
    }
}

/// [`estimate_image_tokens`] for an image whose size in pixels is known (ADR
/// 031): OpenAI's tile formula, the one [`DEFAULT_IMAGE_TOKENS`] is an
/// instance of. The image is fitted into 2048x2048, then to 768 px on its
/// short side (never enlarged), then cut into 512 px tiles.
#[must_use]
pub fn estimate_sized_image_tokens(detail: Option<&str>, width: u32, height: u32) -> u64 {
    if detail == Some("low") {
        return LOW_DETAIL_IMAGE_TOKENS;
    }
    let (long, short) = (
        u64::from(width.max(height)).max(1),
        u64::from(width.min(height)).max(1),
    );
    // Both steps multiply by a fraction at most 1: keep the smaller one.
    let (num, den) = if long * 768 > short * 2048 {
        (2048, long)
    } else {
        (768, short)
    };
    let tiles = |side: u64| {
        let scaled = if num < den { side * num / den } else { side };
        scaled.max(1).div_ceil(512)
    };
    LOW_DETAIL_IMAGE_TOKENS + 170 * tiles(long) * tiles(short)
}

/// Sum the per-image token estimate over every image part of one message's
/// content. Text parts and non-image `extra` payloads contribute nothing
/// here (see [`estimate_text`] for the text side).
fn estimate_content_images(content: &MessageContent) -> u64 {
    match content {
        MessageContent::Text(_) => 0,
        MessageContent::Parts(parts) => parts
            .iter()
            .filter_map(crate::chat::ContentPart::image)
            .map(|img| estimate_image_tokens(img.detail.as_deref()))
            .sum(),
    }
}

/// Estimate the token count of one piece of text. Non-empty text is never
/// zero tokens.
#[must_use]
pub fn estimate_text(text: &str) -> u64 {
    estimate_bytes(text.len())
}

/// [`estimate_text`] for a text of `len` bytes, for callers that know the
/// length without holding the text as one string.
#[must_use]
pub const fn estimate_text_len(len: u64) -> u64 {
    len.div_ceil(BYTES_PER_TOKEN)
}

fn estimate_bytes(len: usize) -> u64 {
    estimate_text_len(len as u64)
}

/// The length of `value` as compact JSON, without building it.
fn json_len(value: &impl serde::Serialize) -> usize {
    struct Length(usize);
    impl std::io::Write for Length {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut length = Length(0);
    // Neither a JSON value nor the writer can fail; a partial length is
    // still an estimate.
    let _ = serde_json::to_writer(&mut length, value);
    length.0
}

/// Estimate the prompt tokens of a chat request: content of every message
/// (text plus the flat per-image estimate for any image parts) plus a fixed
/// per-message overhead, plus the tool definitions and the tool calls of
/// earlier messages (see [`estimate_chat_tools`]). Other `extra` payloads are
/// deliberately ignored - cheap and predictable beats complete.
#[must_use]
pub fn estimate_chat_prompt(req: &ChatRequest) -> u64 {
    req.messages
        .iter()
        .map(|m| {
            PER_MESSAGE_OVERHEAD
                + m.content
                    .as_ref()
                    // The length of the text, never the text itself: joining
                    // the parts would copy the whole prompt just to measure it.
                    .map_or(0, |c| {
                        estimate_bytes(c.text_len()) + estimate_content_images(c)
                    })
        })
        .sum::<u64>()
        .saturating_add(estimate_chat_tools(req))
}

/// The tokens of a chat request's tools: the definitions it offers (`tools`,
/// or the older `functions`) and the calls the assistant made in earlier
/// messages (`tool_calls`, `function_call`), all part of the prompt the
/// provider bills. Estimated from their compact JSON length; allocates
/// nothing.
#[must_use]
pub fn estimate_chat_tools(req: &ChatRequest) -> u64 {
    let length = |extra: &serde_json::Map<String, Value>, keys: [&str; 2]| {
        keys.iter()
            .filter_map(|key| extra.get(*key))
            .filter(|value| !value.is_null())
            .map(|value| estimate_bytes(json_len(value)))
            .sum::<u64>()
    };
    if req.extra.is_empty() && req.messages.iter().all(|m| m.extra.is_empty()) {
        return 0;
    }
    req.messages
        .iter()
        .map(|m| length(&m.extra, ["tool_calls", "function_call"]))
        .sum::<u64>()
        .saturating_add(length(&req.extra, ["tools", "functions"]))
}

/// Call `each` with every piece of text the model wrote in `response`, choice
/// by choice: content, refusal, reasoning (once, when it is sent under both of
/// its names), and the name and arguments of each tool call.
pub fn for_each_output_text(response: &ChatResponse, mut each: impl FnMut(&str)) {
    for choice in &response.choices {
        let message = &choice.message;
        if let Some(content) = &message.content {
            each(&content.text());
        }
        let text = |key: &str| message.extra.get(key).and_then(Value::as_str);
        for text in [
            text("refusal"),
            text("reasoning_content").or_else(|| text("reasoning")),
        ]
        .into_iter()
        .flatten()
        {
            each(text);
        }
        let calls = message
            .extra
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .flat_map(|call| [call.get("function"), call.get("custom")])
            .chain([message.extra.get("function_call")])
            .flatten();
        for call in calls {
            for key in ["name", "arguments", "input"] {
                if let Some(text) = call.get(key).and_then(Value::as_str) {
                    each(text);
                }
            }
        }
    }
}

/// Estimate the output tokens of a chat response from the text the model
/// wrote (see [`for_each_output_text`]).
#[must_use]
pub fn estimate_chat_output(response: &ChatResponse) -> u64 {
    let mut length = 0u64;
    for_each_output_text(response, |text| length += text.len() as u64);
    estimate_text_len(length)
}

/// The part of a chat prompt estimate that is not text: the flat per-image
/// estimate (see [`estimate_image_tokens`]) for every image part of every
/// message, and the tools (see [`estimate_chat_tools`]). A tokenizer pass over
/// the text refines only the text, so this is added to its result unchanged.
#[must_use]
pub fn estimate_chat_non_text(req: &ChatRequest) -> u64 {
    req.messages
        .iter()
        .filter_map(|m| m.content.as_ref())
        .map(estimate_content_images)
        .sum::<u64>()
        .saturating_add(estimate_chat_tools(req))
}

/// Estimate the input tokens of an embeddings request (sum over the batch).
/// Pre-tokenized inputs (token-id arrays) contribute one token per id, with no
/// byte heuristic; text inputs use the byte-per-token heuristic; image parts
/// get the flat per-image estimate, so an image-only item is never zero.
#[must_use]
pub fn estimate_embed_input(req: &EmbedRequest) -> u64 {
    let text: u64 = req.input.iter().map(estimate_text).sum();
    text.saturating_add(estimate_embed_non_text(req))
}

/// The part of an embeddings estimate that is not text: one token per
/// pre-tokenized id, plus the flat per-image estimate (see
/// [`estimate_image_tokens`]) for every image part. A tokenizer pass over the
/// text refines only the text, so this is added to its result unchanged.
#[must_use]
pub fn estimate_embed_non_text(req: &EmbedRequest) -> u64 {
    let images: u64 = match &req.input {
        EmbedInput::Multi(items) => items
            .iter()
            .filter_map(|item| match item {
                EmbedItem::Parts(parts) => Some(parts),
                EmbedItem::Text(_) => None,
            })
            .flatten()
            .filter_map(crate::chat::ContentPart::image)
            .map(|img| estimate_image_tokens(img.detail.as_deref()))
            .sum(),
        _ => 0,
    };
    images.saturating_add(req.input.token_count())
}

/// Estimate the tokens processed by a rerank request: the query is compared
/// against every document, so it counts once per document. A document counts
/// as the text the provider will rank (its `rank_fields` reduction for an
/// object document, see [`RerankDocument::rank_text`](crate::rerank::RerankDocument::rank_text)).
#[must_use]
pub fn estimate_rerank(req: &RerankRequest) -> u64 {
    let query = estimate_text(&req.query);
    let rank_fields = req.rank_fields.as_deref();
    req.documents
        .iter()
        .map(|d| query + estimate_text(&d.rank_text(rank_fields)))
        .sum()
}

/// Estimate the input tokens of an image generation request (ADR 024): the
/// prompt, plus the vendor `instructions` when the body carries them.
/// Reference images are not counted (their bytes are never read here).
#[must_use]
pub fn estimate_image_prompt(req: &crate::image::ImageRequest) -> u64 {
    let instructions = req
        .extra
        .get("instructions")
        .and_then(serde_json::Value::as_str)
        .map_or(0, estimate_text);
    estimate_text(&req.prompt) + instructions
}

/// Estimate the input tokens of an image edit request (ADR 025): the prompt
/// and any `instructions` as text, plus the flat per-image estimate for each
/// input image and the mask (the bytes are never decoded).
#[must_use]
pub fn estimate_image_edit_prompt(req: &crate::image::ImageEditRequest) -> u64 {
    let instructions = req
        .extra
        .get("instructions")
        .and_then(serde_json::Value::as_str)
        .map_or(0, estimate_text);
    req.prompt
        .as_deref()
        .map_or(0, estimate_text)
        .saturating_add(instructions)
        .saturating_add(estimate_image_edit_images(req))
}

/// The part of [`estimate_image_edit_prompt`] that is images: the flat
/// per-image estimate for every input image and the mask. Priced apart from
/// text by vendors that bill image input at its own rate.
#[must_use]
pub fn estimate_image_edit_images(req: &crate::image::ImageEditRequest) -> u64 {
    u64::try_from(req.images.len() + usize::from(req.mask.is_some()))
        .unwrap_or(u64::MAX)
        .saturating_mul(estimate_image_tokens(None))
}

/// Output tokens assumed for one raster image when the upstream reports no
/// usage: what Gemini bills for an image up to 1024x1024. A flat figure, like
/// [`estimate_image_tokens`] on the input side: the size in bytes of a
/// compressed image says nothing about its token count.
const DEFAULT_OUTPUT_IMAGE_TOKENS: u64 = 1_290;

/// Estimate the output tokens of generated images (ADR 003 fallback when the
/// upstream reports no usage). `format` is the response's `output_format`.
/// SVG is text, so its markup is estimated like any text from
/// `decoded_bytes`; every other format gets a flat per-image figure. Never
/// zero for a non-empty response.
#[must_use]
pub fn estimate_image_output(format: Option<&str>, images: u64, decoded_bytes: u64) -> u64 {
    if format.is_some_and(|f| f.eq_ignore_ascii_case("svg")) {
        decoded_bytes.div_ceil(BYTES_PER_TOKEN)
    } else {
        images.saturating_mul(DEFAULT_OUTPUT_IMAGE_TOKENS)
    }
}

/// Input tokens assumed per minute of audio when the upstream reports none
/// (ADR 026): OpenAI's own rate for its transcribe models.
pub const AUDIO_TOKENS_PER_MINUTE: f64 = 1_000.0;

/// Transcript tokens reserved per minute of audio at admission (ADR 026):
/// fast speech is about 160 words, so 200 tokens, a minute.
pub const TRANSCRIPT_TOKENS_PER_MINUTE: f64 = 200.0;

/// Estimate the input tokens of `seconds` of audio (ADR 026), never zero for
/// a positive duration.
#[must_use]
pub fn estimate_audio_tokens(seconds: f64) -> u64 {
    per_minute(seconds, AUDIO_TOKENS_PER_MINUTE)
}

/// The transcript allowance reserved for `seconds` of audio (ADR 026).
#[must_use]
pub fn reserve_transcript_tokens(seconds: f64) -> u64 {
    per_minute(seconds, TRANSCRIPT_TOKENS_PER_MINUTE)
}

/// Estimate the input tokens of a speech-to-text request: the audio by its
/// estimated duration, plus the `prompt` as text.
#[must_use]
pub fn estimate_transcription_input(req: &crate::transcription::TranscriptionRequest) -> u64 {
    estimate_audio_tokens(req.file.estimated_seconds())
        .saturating_add(req.prompt.as_deref().map_or(0, estimate_text))
}

/// Estimate the input tokens of `pages` OCR'd pages (ADR 027, D9, D10): the
/// flat per-image estimate of ADR 003 for each page.
#[must_use]
pub fn estimate_ocr_pages(pages: u64) -> u64 {
    pages.saturating_mul(estimate_image_tokens(None))
}

/// Estimate the input tokens of an OCR request at admission: the image
/// estimate for each page it is expected to have (ADR 027, D10).
#[must_use]
pub fn estimate_ocr_input(req: &crate::ocr::OcrRequest) -> u64 {
    estimate_ocr_pages(req.expected_pages())
}

/// The output allowance reserved for `pages` OCR'd pages at admission
/// (ADR 027, D10).
#[must_use]
pub fn reserve_ocr_output(pages: u64) -> u64 {
    reserve_ocr_output_capped(pages, None)
}

/// [`reserve_ocr_output`] for a model whose own output cap per page is
/// `cap` (a chat-backed OCR model's `ocr_max_tokens`): the larger of the
/// cap and the default allowance per page (ADR 027, D10).
#[must_use]
pub fn reserve_ocr_output_capped(pages: u64, cap: Option<u32>) -> u64 {
    let per_page = cap.map_or(crate::ocr::RESERVED_TOKENS_PER_PAGE, |cap| {
        u64::from(cap).max(crate::ocr::RESERVED_TOKENS_PER_PAGE)
    });
    pages.saturating_mul(per_page)
}

/// `seconds` at `rate` tokens per minute, rounded up; at least 1 for a
/// positive duration, 0 for a non-positive or non-finite one.
fn per_minute(seconds: f64, rate: f64) -> u64 {
    if !seconds.is_finite() || seconds <= 0.0 {
        return 0;
    }
    let tokens = (seconds / 60.0 * rate).ceil();
    // Saturates at u64::MAX for absurd durations; never negative here.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let tokens = tokens as u64;
    tokens.max(1)
}

/// Estimate the input tokens of a decision request (ADR 003, 016): the
/// input once (text, raw state, and the flat per-image estimate per
/// `detail`), plus every question as sent. A question that carries its
/// client TypeSafe body counts that body, so TypeSafe-format requests
/// estimate as the state once plus each question body.
#[must_use]
pub fn estimate_decisions(req: &crate::decisions::DecisionRequest) -> u64 {
    use crate::decisions::{Input, Part, QuestionKind};
    let input = match req.input() {
        Input::Text(s) => estimate_text(s),
        Input::Structured(raw) => estimate_text(raw.get()),
        Input::Messages(parts) => parts
            .iter()
            .map(|p| match p {
                Part::Text(t) => estimate_text(&t.as_prompt()),
                Part::Image(img) => estimate_image_tokens(img.detail.as_deref()),
            })
            .sum(),
    };
    let questions: u64 = req
        .questions()
        .iter()
        .map(|q| {
            if let Some(raw) = &q.raw {
                return estimate_text(raw.get());
            }
            let mut text = q
                .instructions
                .as_ref()
                .map_or(0, |t| estimate_text(&t.as_prompt()));
            match &q.kind {
                QuestionKind::Predicate { criteria } => {
                    if let Some(c) = criteria {
                        for t in [&c.when_true, &c.when_false].into_iter().flatten() {
                            text += estimate_text(&t.as_prompt());
                        }
                    }
                }
                QuestionKind::Choice { choices } => {
                    for c in choices {
                        text += estimate_text(&c.value.wire_key());
                        text += c
                            .description
                            .as_ref()
                            .map_or(0, |d| estimate_text(&d.as_prompt()));
                    }
                }
                QuestionKind::Score { levels } => {
                    for l in levels {
                        text += estimate_text(&l.label.as_prompt());
                        text += l
                            .description
                            .as_ref()
                            .map_or(0, |d| estimate_text(&d.as_prompt()));
                    }
                }
            }
            text
        })
        .sum();
    input.saturating_add(questions)
}

/// Output tokens assumed per decision question, and per option or level of it.
const DECISION_OUTPUT_PER_QUESTION: u64 = 16;
const DECISION_OUTPUT_PER_OPTION: u64 = 4;

/// Output tokens to reserve for a decision request on a model that prices
/// them. An answer is a value and a probability per option, so it grows with
/// the questions and their options, not with the input.
#[must_use]
pub fn estimate_decision_output(req: &crate::decisions::DecisionRequest) -> u64 {
    use crate::decisions::QuestionKind;
    req.questions().iter().fold(0, |sum: u64, q| {
        let options = match &q.kind {
            QuestionKind::Predicate { .. } => 0,
            QuestionKind::Choice { choices } => choices.len(),
            QuestionKind::Score { levels } => levels.len(),
        };
        let options = u64::try_from(options).unwrap_or(u64::MAX);
        sum.saturating_add(DECISION_OUTPUT_PER_QUESTION)
            .saturating_add(options.saturating_mul(DECISION_OUTPUT_PER_OPTION))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ChatMessage, ContentPart, ImageUrl, MessageContent};

    #[test]
    fn audio_is_estimated_per_minute_and_never_zero() {
        assert_eq!(estimate_audio_tokens(60.0), 1_000);
        assert_eq!(estimate_audio_tokens(90.0), 1_500);
        assert_eq!(estimate_audio_tokens(0.01), 1);
        assert_eq!(estimate_audio_tokens(0.0), 0);
        assert_eq!(estimate_audio_tokens(f64::NAN), 0);
        assert_eq!(reserve_transcript_tokens(60.0), 200);
    }

    fn msg(content: &str) -> ChatMessage {
        ChatMessage {
            role: "user".to_owned(),
            content: Some(crate::chat::MessageContent::Text(content.to_owned())),
            name: None,
            extra: serde_json::Map::new(),
        }
    }

    fn text_part(text: &str) -> ContentPart {
        ContentPart {
            kind: "text".to_owned(),
            text: Some(text.to_owned()),
            image_url: None,
            extra: serde_json::Map::new(),
        }
    }

    fn image_part(detail: Option<&str>) -> ContentPart {
        ContentPart {
            kind: "image_url".to_owned(),
            text: None,
            image_url: Some(ImageUrl {
                url: "data:image/png;base64,AAAA".to_owned(),
                detail: detail.map(str::to_owned),
            }),
            extra: serde_json::Map::new(),
        }
    }

    fn parts_msg(parts: Vec<ContentPart>) -> ChatMessage {
        ChatMessage {
            role: "user".to_owned(),
            content: Some(MessageContent::Parts(parts)),
            name: None,
            extra: serde_json::Map::new(),
        }
    }

    fn request(messages: Vec<ChatMessage>) -> ChatRequest {
        ChatRequest {
            model: "m".to_owned(),
            messages,
            temperature: None,
            top_p: None,
            max_tokens: None,
            n: None,
            stop: None,
            stream: false,
            extra: serde_json::Map::new(),
        }
    }

    #[test]
    fn text_estimate_is_never_zero_for_non_empty_input() {
        assert_eq!(estimate_text(""), 0);
        assert_eq!(estimate_text("a"), 1);
        assert_eq!(estimate_text("abcd"), 1);
        assert_eq!(estimate_text("abcde"), 2);
        // Multi-byte UTF-8 counts bytes, not chars.
        assert_eq!(estimate_text("éé"), 1); // 4 bytes
    }

    #[test]
    fn chat_prompt_counts_all_messages_plus_overhead() {
        let req = ChatRequest {
            model: "m".to_owned(),
            messages: vec![msg("12345678"), msg("")],
            temperature: None,
            top_p: None,
            max_tokens: None,
            n: None,
            stop: None,
            stream: false,
            extra: serde_json::Map::new(),
        };
        // 8 bytes → 2 tokens + 4 overhead, empty → 0 + 4 overhead.
        assert_eq!(estimate_chat_prompt(&req), 10);
    }

    #[test]
    fn chat_parts_are_measured_as_one_text_without_joining_them() {
        // Three one-byte parts are 3 bytes of text: 1 token, exactly what the
        // joined text would give (not 1 token per part).
        let split = request(vec![parts_msg(vec![
            text_part("a"),
            text_part("b"),
            text_part("c"),
        ])]);
        let joined = request(vec![msg("abc")]);
        assert_eq!(estimate_chat_prompt(&split), estimate_chat_prompt(&joined));
        assert_eq!(estimate_chat_prompt(&split), PER_MESSAGE_OVERHEAD + 1);
    }

    #[test]
    fn embed_input_sums_the_batch() {
        let req: EmbedRequest =
            serde_json::from_str(r#"{"model":"m","input":["abcd","efghijkl"]}"#)
                .expect("valid request");
        assert_eq!(estimate_embed_input(&req), 3);
    }

    #[test]
    fn embed_token_arrays_count_one_per_id() {
        let single: EmbedRequest =
            serde_json::from_str(r#"{"model":"m","input":[1,2,3,4]}"#).expect("valid request");
        assert_eq!(estimate_embed_input(&single), 4);

        let batch: EmbedRequest = serde_json::from_str(r#"{"model":"m","input":[[1,2],[3,4,5]]}"#)
            .expect("valid request");
        assert_eq!(estimate_embed_input(&batch), 5);
    }

    #[test]
    fn embed_image_only_item_is_never_zero() {
        let req: EmbedRequest = serde_json::from_str(
            r#"{"model":"m","input":[[
                {"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}}]]}"#,
        )
        .expect("valid request");
        assert_eq!(estimate_embed_input(&req), DEFAULT_IMAGE_TOKENS);
    }

    #[test]
    fn embed_images_add_the_flat_estimate_to_the_text() {
        let req: EmbedRequest = serde_json::from_str(
            r#"{"model":"m","input":["abcd",[
                {"type":"text","text":"abcdefgh"},
                {"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA","detail":"low"}},
                {"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}}]]}"#,
        )
        .expect("valid request");
        assert_eq!(
            estimate_embed_input(&req),
            1 + 2 + LOW_DETAIL_IMAGE_TOKENS + DEFAULT_IMAGE_TOKENS
        );
        assert_eq!(
            estimate_embed_non_text(&req),
            LOW_DETAIL_IMAGE_TOKENS + DEFAULT_IMAGE_TOKENS
        );
    }

    #[test]
    fn rerank_counts_query_once_per_document() {
        let req: RerankRequest =
            serde_json::from_str(r#"{"model":"m","query":"abcd","documents":["abcd","abcdefgh"]}"#)
                .expect("valid request");
        // (1 query + 1 doc) + (1 query + 2 doc) = 5
        assert_eq!(estimate_rerank(&req), 5);
    }

    #[test]
    fn rerank_counts_the_fields_the_provider_will_rank() {
        // Object documents with no `text` field: the ranked text is the
        // `rank_fields` reduction ("abcd\nabcdefgh" = 13 bytes, 4 tokens), not
        // the empty string.
        let req: RerankRequest = serde_json::from_str(
            r#"{"model":"m","query":"abcd","rank_fields":["title","body"],
                "documents":[{"title":"abcd","body":"abcdefgh"},{"title":"abcd"}]}"#,
        )
        .expect("valid request");
        // (1 query + 4 doc) + (1 query + 1 doc) = 7
        assert_eq!(estimate_rerank(&req), 7);
    }

    #[test]
    fn rerank_object_documents_without_rank_fields_count_their_text() {
        let req: RerankRequest = serde_json::from_str(
            r#"{"model":"m","query":"abcd","documents":[{"text":"abcdefgh","id":"zzzzzzzzzzzz"}]}"#,
        )
        .expect("valid request");
        assert_eq!(estimate_rerank(&req), 3);
    }

    #[test]
    fn image_part_adds_strictly_more_tokens_than_text_only() {
        let text_only = request(vec![parts_msg(vec![text_part("hello")])]);
        let with_image = request(vec![parts_msg(vec![text_part("hello"), image_part(None)])]);
        assert!(estimate_chat_prompt(&with_image) > estimate_chat_prompt(&text_only));
        assert_eq!(
            estimate_chat_prompt(&with_image) - estimate_chat_prompt(&text_only),
            DEFAULT_IMAGE_TOKENS
        );
    }

    #[test]
    fn image_only_message_is_no_longer_undercounted_to_overhead_alone() {
        let req = request(vec![parts_msg(vec![image_part(None)])]);
        assert_eq!(
            estimate_chat_prompt(&req),
            PER_MESSAGE_OVERHEAD + DEFAULT_IMAGE_TOKENS
        );
    }

    #[test]
    fn a_sized_image_follows_the_tile_formula() {
        let sized = |w, h| estimate_sized_image_tokens(None, w, h);
        assert_eq!(sized(1024, 1024), estimate_image_tokens(None));
        // The two examples of OpenAI's documentation.
        assert_eq!(sized(2048, 4096), 1105);
        assert_eq!(estimate_sized_image_tokens(Some("low"), 4096, 8192), 85);
        // Never enlarged, never zero, and no overflow.
        assert_eq!(sized(512, 512), 255);
        assert_eq!(sized(300, 100), 255);
        assert_eq!(sized(0, 0), 255);
        assert_eq!(sized(u32::MAX, 1), 85 + 170 * 4);
        assert_eq!(sized(u32::MAX, u32::MAX), 765);
    }

    #[test]
    fn low_detail_image_uses_the_flat_openai_low_detail_cost() {
        let text_only = request(vec![parts_msg(vec![text_part("hi")])]);
        let with_low = request(vec![parts_msg(vec![
            text_part("hi"),
            image_part(Some("low")),
        ])]);
        assert_eq!(
            estimate_chat_prompt(&with_low) - estimate_chat_prompt(&text_only),
            LOW_DETAIL_IMAGE_TOKENS
        );
    }

    #[test]
    fn chat_non_text_is_the_image_share_of_the_prompt_estimate() {
        let text_only = request(vec![msg("hello"), parts_msg(vec![text_part("hi")])]);
        assert_eq!(estimate_chat_non_text(&text_only), 0);

        let with_images = request(vec![
            msg("hello"),
            parts_msg(vec![text_part("hi"), image_part(None)]),
            parts_msg(vec![image_part(Some("low"))]),
        ]);
        assert_eq!(
            estimate_chat_non_text(&with_images),
            DEFAULT_IMAGE_TOKENS + LOW_DETAIL_IMAGE_TOKENS
        );
    }

    #[test]
    fn high_and_auto_and_unset_detail_use_the_same_default_estimate() {
        let high = request(vec![parts_msg(vec![image_part(Some("high"))])]);
        let auto = request(vec![parts_msg(vec![image_part(Some("auto"))])]);
        let unset = request(vec![parts_msg(vec![image_part(None)])]);
        assert_eq!(estimate_chat_prompt(&high), estimate_chat_prompt(&auto));
        assert_eq!(estimate_chat_prompt(&auto), estimate_chat_prompt(&unset));
    }

    #[test]
    fn multiple_images_scale_linearly_per_image() {
        let one = request(vec![parts_msg(vec![image_part(None)])]);
        let three = request(vec![parts_msg(vec![
            image_part(None),
            image_part(None),
            image_part(None),
        ])]);
        assert_eq!(
            estimate_chat_prompt(&three) - estimate_chat_prompt(&one),
            2 * DEFAULT_IMAGE_TOKENS
        );
    }

    #[test]
    fn decisions_counts_state_once_plus_every_question() {
        use crate::decisions::format::parse;
        // state `"abcdef"` is 8 bytes (2 tokens); each question body below is
        // 36 bytes (9 tokens).
        let body = r#"{"model":"m","state":"abcdef","questions":{
                "a":{"type":"noul","instructions":"?!"},
                "b":{"type":"noul","instructions":"!?"}}}"#;
        let (_, req) = parse(body.as_bytes()).expect("valid request");
        assert_eq!(estimate_decisions(&req), 2 + 9 + 9);
    }

    #[test]
    fn decisions_estimate_counts_images_by_detail() {
        use crate::decisions::{DecisionRequest, Image, Input, Part, Question, QuestionKind, Text};
        let q = Question {
            name: None,
            instructions: Some(Text::Plain("q".into())),
            kind: QuestionKind::Predicate { criteria: None },
            raw: None,
        };
        let req = DecisionRequest::new(
            "m".into(),
            Input::Messages(vec![
                Part::Image(Image {
                    data_url: "data:x".into(),
                    detail: Some("low".into()),
                }),
                Part::Image(Image {
                    data_url: "data:y".into(),
                    detail: None,
                }),
            ]),
            vec![q],
        );
        assert!(
            estimate_decisions(&req)
                >= estimate_image_tokens(Some("low")) + estimate_image_tokens(None)
        );
    }

    #[test]
    fn ocr_pages_cost_the_image_estimate_and_reserve_two_thousand_tokens_each() {
        assert_eq!(estimate_ocr_pages(2), 2 * estimate_image_tokens(None));
        assert_eq!(reserve_ocr_output(3), 6_000);
        // A chat-backed model's own cap, when larger.
        assert_eq!(reserve_ocr_output_capped(3, Some(8_192)), 24_576);
        assert_eq!(reserve_ocr_output_capped(3, Some(100)), 6_000);
        assert_eq!(reserve_ocr_output_capped(3, None), 6_000);
        let req = crate::ocr::OcrRequest::from_json(serde_json::json!({
            "model": "m",
            "document": { "document_url": "https://example.com/a.pdf" },
            "pages": [0, 1, 2]
        }))
        .unwrap();
        assert_eq!(estimate_ocr_input(&req), 3 * estimate_image_tokens(None));
    }

    /// ADR 030: tool definitions and the tool calls of earlier messages are
    /// part of the prompt, and an explicit null is not.
    #[test]
    fn tools_and_tool_history_count_in_the_prompt() {
        let request =
            |body: serde_json::Value| -> ChatRequest { serde_json::from_value(body).unwrap() };
        let plain = request(serde_json::json!({
            "model": "m", "messages": [{ "role": "user", "content": "hi" }], "tools": null
        }));
        assert_eq!(estimate_chat_tools(&plain), 0);

        let tools = serde_json::json!([{ "type": "function", "function": { "name": "get" } }]);
        let calls =
            serde_json::json!([{ "id": "t", "function": { "name": "get", "arguments": "{}" } }]);
        let expected = estimate_text(&tools.to_string()) + estimate_text(&calls.to_string());
        let with_tools = request(serde_json::json!({
            "model": "m", "tools": tools,
            "messages": [
                { "role": "user", "content": "hi" },
                { "role": "assistant", "content": null, "tool_calls": calls }
            ]
        }));
        assert_eq!(estimate_chat_tools(&with_tools), expected);
        assert_eq!(
            estimate_chat_prompt(&with_tools),
            estimate_chat_prompt(&plain) + PER_MESSAGE_OVERHEAD + expected
        );
        assert_eq!(estimate_chat_non_text(&with_tools), expected);
    }

    /// Everything the model wrote counts, and reasoning sent under both of
    /// its names counts once.
    #[test]
    fn every_kind_of_output_counts_in_a_response() {
        let response: ChatResponse = serde_json::from_value(serde_json::json!({
            "id": "c", "object": "chat.completion", "created": 1, "model": "m",
            "choices": [{ "index": 0, "finish_reason": "tool_calls", "message": {
                "role": "assistant", "content": "ab", "refusal": "no",
                "reasoning_content": "think", "reasoning": "think",
                "tool_calls": [
                    { "id": "1", "type": "function", "function": { "name": "get", "arguments": "{}" } },
                    { "id": "2", "type": "custom", "custom": { "name": "run", "input": "ls" } }
                ]
            } }]
        }))
        .unwrap();
        let mut text = String::new();
        for_each_output_text(&response, |piece| text.push_str(piece));
        assert_eq!(text, "abnothinkget{}runls");
        assert_eq!(estimate_chat_output(&response), estimate_text(&text));
    }
}
