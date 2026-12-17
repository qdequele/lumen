//! Google's Gemini Decisions wire codec and provider (ADR 028):
//! `POST {base}/v1beta/decisions` with `x-goog-api-key`, for
//! `gemini-decision-1` and `gemini-decision-2`.
//!
//! Close to the TypeSafe format, but with `input` instead of `state`,
//! string-only text fields, `{true,false}_description` predicate criteria,
//! restricted question ids and its own `usage`, so every question is
//! synthesized (no verbatim passthrough) under a positional id.

use async_trait::async_trait;
use lumen_core::decisions::format::object_entries;
use lumen_core::decisions::{
    ChoiceOption, DecisionLimits, DecisionRequest, DecisionResponse, DecisionUsage, Image, Input,
    Level, PackLimits, Part, PredicateCriteria, Question, QuestionKind, Text,
};
use lumen_core::{DecisionProvider, ProviderError};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Serialize, Serializer};
use tokio_util::sync::CancellationToken;

use super::family::{decode_answers, request_size_hint};
use crate::http::post_json_with_raw_headers;
use crate::mapping;

/// The provider kind, for logs and errors.
const KIND: &str = "google";

/// Default Gemini Developer API root.
pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";

/// What `gemini-decision-1` and `gemini-decision-2` accept (ADR 028, G6).
pub const LIMITS: DecisionLimits = DecisionLimits {
    max_questions: Some(1000),
    min_choice_options: 2,
    max_choice_options: 255,
    min_score_levels: 2,
    max_score_levels: 255,
    predicate_needs_instructions: true,
    string_keyed_choices: true,
    max_images: None,
    pack: PackLimits {
        max_call_tokens: 128_000,
        max_docs_per_call: 100,
        concurrency: 4,
    },
};

fn translation(msg: impl Into<String>) -> ProviderError {
    ProviderError::Translation(msg.into())
}

/// Google's `error.code` values for a blocked input (ADR 028, G8).
const SAFETY_CODES: &[&str] = &[
    "safety",
    "prohibited_content",
    "blocklist",
    "image_safety",
    "content_blocked",
];

/// The shared classification, plus Google's safety block: a 4xx whose
/// top-level `error.code` is exactly one of [`SAFETY_CODES`] is a
/// content-filter refusal, always reported as 400 (the documented status).
/// Scoped to this call so no other vendor's body (which may echo request
/// JSON) is read for these generic words.
///
/// The upstream message is never logged: Google's validation errors name
/// the broken rule and can quote a question or an option, which is request
/// content. Only the provider, the status and a well-formed vendor code are.
#[must_use]
pub fn classify_error(
    provider: &str,
    status: u16,
    retry_after: Option<std::time::Duration>,
    body: &[u8],
) -> ProviderError {
    #[derive(Deserialize)]
    struct Envelope {
        error: Inner,
    }
    #[derive(Deserialize)]
    struct Inner {
        code: String,
    }
    let code = serde_json::from_slice::<Envelope>(body)
        .ok()
        .map(|e| e.error.code)
        .filter(|c| c.len() <= 64 && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
    if !body.is_empty() {
        tracing::warn!(
            provider,
            status,
            upstream_code = code.as_deref().unwrap_or("-"),
            "upstream returned an error"
        );
    }
    if (400..500).contains(&status) && code.as_deref().is_some_and(|c| SAFETY_CODES.contains(&c)) {
        return ProviderError::ContentFiltered {
            provider: provider.to_owned(),
            status: 400,
        };
    }
    mapping::classify_error_unlogged(provider, status, retry_after, body)
}

/// Positional wire ids (`q0`, `q1`, ...): always within Google's
/// `[A-Za-z0-9_-]{1,64}`, whatever the client named its questions (G4).
#[must_use]
pub fn wire_ids(questions: &[Question]) -> Vec<String> {
    (0..questions.len()).map(|i| format!("q{i}")).collect()
}

/// Encode `req` for Google.
///
/// # Errors
/// [`ProviderError::Translation`] if serialization fails.
pub fn encode(
    req: &DecisionRequest,
    upstream_id: &str,
    ids: &[String],
) -> Result<Vec<u8>, ProviderError> {
    let mut out = Vec::with_capacity(request_size_hint(req));
    serde_json::to_writer(
        &mut out,
        &WireRequest {
            req,
            upstream_id,
            ids,
        },
    )
    .map_err(|_| translation("google decisions request could not be serialized"))?;
    Ok(out)
}

struct WireRequest<'a> {
    req: &'a DecisionRequest,
    upstream_id: &'a str,
    ids: &'a [String],
}

impl Serialize for WireRequest<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(3))?;
        map.serialize_entry("model", self.upstream_id)?;
        map.serialize_entry("input", &InputOut(self.req.input()))?;
        map.serialize_entry("questions", &QuestionsOut(self.req.questions(), self.ids))?;
        map.end()
    }
}

/// Text parts joined with a blank line, as every other codec joins them.
fn joined(parts: &[&Text]) -> String {
    parts
        .iter()
        .map(|t| t.as_prompt())
        .collect::<Vec<_>>()
        .join("\n\n")
}

struct InputOut<'a>(&'a Input);

impl Serialize for InputOut<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Input::Text(text) => s.serialize_str(text),
            Input::Structured(raw) => s.serialize_str(&lumen_core::decisions::raw_as_prompt(raw)),
            Input::Messages(parts) if !parts.iter().any(|p| matches!(p, Part::Image(_))) => {
                let texts: Vec<&Text> = parts
                    .iter()
                    .filter_map(|p| match p {
                        Part::Text(t) => Some(t),
                        Part::Image(_) => None,
                    })
                    .collect();
                s.serialize_str(&joined(&texts))
            }
            Input::Messages(parts) => {
                // Google concatenates adjacent text blocks with no separator:
                // merge each run of text parts into one block ourselves (G5).
                let mut seq = s.serialize_seq(None)?;
                let mut run: Vec<&Text> = Vec::new();
                for part in parts {
                    match part {
                        Part::Text(t) => run.push(t),
                        Part::Image(img) => {
                            if !run.is_empty() {
                                seq.serialize_element(&TextBlock(&joined(&run)))?;
                                run.clear();
                            }
                            seq.serialize_element(&ImageBlock(img))?;
                        }
                    }
                }
                if !run.is_empty() {
                    seq.serialize_element(&TextBlock(&joined(&run)))?;
                }
                seq.end()
            }
        }
    }
}

struct TextBlock<'a>(&'a str);

impl Serialize for TextBlock<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(2))?;
        map.serialize_entry("type", "text")?;
        map.serialize_entry("text", self.0)?;
        map.end()
    }
}

/// `(mime, base64 data)` of a `data:<mime>;base64,<data>` URL whose media
/// type carries no parameter; `None` for anything else (the edge accepts
/// every `data:` URL, Google takes only a bare MIME type and base64).
fn base64_data_url(url: &str) -> Option<(&str, &str)> {
    let (mime, data) = url.strip_prefix("data:")?.split_once(";base64,")?;
    (!mime.is_empty() && !mime.contains([';', ','])).then_some((mime, data))
}

/// Whether every image of `req` is a base64 `data:` URL Google can take.
fn images_are_sendable(req: &DecisionRequest) -> bool {
    match req.input() {
        Input::Messages(parts) => parts.iter().all(|p| match p {
            Part::Image(img) => base64_data_url(&img.data_url).is_some(),
            Part::Text(_) => true,
        }),
        _ => true,
    }
}

struct ImageBlock<'a>(&'a Image);

impl Serialize for ImageBlock<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        // `decide` refuses any other image before encoding (a client error).
        let (mime, data) = base64_data_url(&self.0.data_url)
            .ok_or_else(|| serde::ser::Error::custom("image is not a base64 data URL"))?;
        let resolution = match self.0.detail.as_deref() {
            Some("low") => Some("low"),
            Some("high") => Some("high"),
            _ => None,
        };
        let mut map = s.serialize_map(None)?;
        map.serialize_entry("type", "image")?;
        map.serialize_entry("data", data)?;
        map.serialize_entry("mime_type", mime)?;
        if let Some(r) = resolution {
            map.serialize_entry("resolution", r)?;
        }
        map.end()
    }
}

struct QuestionsOut<'a>(&'a [Question], &'a [String]);

impl Serialize for QuestionsOut<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(self.0.len()))?;
        for (q, id) in self.0.iter().zip(self.1) {
            map.serialize_entry(id, &QuestionOut(q))?;
        }
        map.end()
    }
}

/// A question with every text field as a string (G4).
struct QuestionOut<'a>(&'a Question);

impl Serialize for QuestionOut<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let q = self.0;
        let mut map = s.serialize_map(None)?;
        let kind = match q.kind {
            QuestionKind::Predicate { .. } => "noul",
            QuestionKind::Choice { .. } => "choice",
            QuestionKind::Score { .. } => "score",
        };
        map.serialize_entry("type", kind)?;
        if let Some(instructions) = &q.instructions {
            map.serialize_entry("instructions", &instructions.as_prompt())?;
        }
        match &q.kind {
            QuestionKind::Predicate { criteria: Some(c) }
                if c.when_true.is_some() || c.when_false.is_some() =>
            {
                map.serialize_entry("criteria", &PredicateOut(c))?;
            }
            QuestionKind::Predicate { .. } => {}
            QuestionKind::Choice { choices } => {
                map.serialize_entry("criteria", &ChoicesOut(choices))?;
            }
            QuestionKind::Score { levels } => {
                map.serialize_entry("criteria", &LevelsOut(levels))?;
            }
        }
        map.end()
    }
}

struct PredicateOut<'a>(&'a PredicateCriteria);

impl Serialize for PredicateOut<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        // Both keys, an absent side as `""` (as for an undescribed option).
        fn side(t: Option<&Text>) -> std::borrow::Cow<'_, str> {
            t.map_or(std::borrow::Cow::Borrowed(""), Text::as_prompt)
        }
        let mut map = s.serialize_map(Some(2))?;
        map.serialize_entry("true_description", &side(self.0.when_true.as_ref()))?;
        map.serialize_entry("false_description", &side(self.0.when_false.as_ref()))?;
        map.end()
    }
}

struct ChoicesOut<'a>(&'a [ChoiceOption]);

impl Serialize for ChoicesOut<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(self.0.len()))?;
        for option in self.0 {
            let description = option
                .description
                .as_ref()
                .map_or(std::borrow::Cow::Borrowed(""), Text::as_prompt);
            map.serialize_entry(&option.value.wire_key(), &description)?;
        }
        map.end()
    }
}

struct LevelsOut<'a>(&'a [Level]);

impl Serialize for LevelsOut<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut seq = s.serialize_seq(Some(self.0.len()))?;
        for level in self.0 {
            match &level.description {
                None => seq.serialize_element(&level.label.as_prompt())?,
                Some(d) => seq.serialize_element(&format!(
                    "{}: {}",
                    level.label.as_prompt(),
                    d.as_prompt()
                ))?,
            }
        }
        seq.end()
    }
}

#[derive(Deserialize)]
struct WireUsage {
    total_input_tokens: u32,
    #[serde(default)]
    total_output_tokens: u32,
}

/// Decode a Google response into answers in request order (G7).
///
/// # Errors
/// [`ProviderError::Translation`] (`LM-3002`) for a malformed body, a
/// missing or extra answer, an answer whose type does not match its
/// question, or a choice outside the request's options.
pub fn decode(
    bytes: &[u8],
    req: &DecisionRequest,
    ids: &[String],
) -> Result<DecisionResponse, ProviderError> {
    let entries = object_entries(bytes, "response")
        .map_err(|e| translation(format!("{KIND} response: {e}")))?;
    let mut usage = None;
    let mut answers_raw = None;
    for (key, value) in &entries {
        match key.as_str() {
            "usage" => {
                usage = serde_json::from_str::<WireUsage>(value.get())
                    .ok()
                    .map(|u| DecisionUsage {
                        input_tokens: u.total_input_tokens,
                        output_tokens: u.total_output_tokens,
                        ..DecisionUsage::default()
                    });
            }
            "answers" => answers_raw = Some(value),
            _ => {}
        }
    }
    let answers_raw =
        answers_raw.ok_or_else(|| translation(format!("{KIND} response: missing `answers`")))?;
    let answers = decode_answers(answers_raw, req, ids, KIND)?;
    Ok(DecisionResponse {
        // Google names no model: the upstream id the gateway sent.
        model: req.model.clone(),
        answers,
        usage,
        upstream: None,
    })
}

/// The `google` kind's decision provider (`gemini-decision-*`).
pub struct GoogleDecisionProvider {
    client: reqwest::Client,
    provider_name: String,
    url: String,
    /// Sent as `x-goog-api-key`; redacted from `Debug`, never logged.
    api_key: Option<String>,
}

impl GoogleDecisionProvider {
    /// Construct a provider. `base_url` defaults to the public Gemini API
    /// root; a trailing `/v1beta` is tolerated.
    #[must_use]
    pub fn new(
        client: reqwest::Client,
        provider_name: impl Into<String>,
        base_url: Option<String>,
        api_key: Option<String>,
    ) -> Self {
        let base = base_url.unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
        let base = base.trim_end_matches('/');
        let base = base.strip_suffix("/v1beta").unwrap_or(base);
        Self {
            client,
            provider_name: provider_name.into(),
            url: format!("{base}/v1beta/decisions"),
            api_key,
        }
    }
}

/// Redacted so the API key can never reach a log line via `{:?}`.
impl std::fmt::Debug for GoogleDecisionProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GoogleDecisionProvider")
            .field("provider_name", &self.provider_name)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl DecisionProvider for GoogleDecisionProvider {
    async fn decide(
        &self,
        req: DecisionRequest,
        cancel: CancellationToken,
    ) -> Result<DecisionResponse, ProviderError> {
        if !images_are_sendable(&req) {
            return Err(ProviderError::UnsupportedInput {
                provider: self.provider_name.clone(),
                reason: "images other than `data:<mime>;base64,` URLs".to_owned(),
            });
        }
        let ids = wire_ids(req.questions());
        let body = encode(&req, &req.model, &ids)?;
        let headers = [("x-goog-api-key", self.api_key.as_deref().unwrap_or(""))];
        let bytes = post_json_with_raw_headers(
            &self.client,
            &self.url,
            body,
            &headers,
            &self.provider_name,
            &cancel,
            classify_error,
        )
        .await?;
        decode(&bytes, &req, &ids)
    }

    fn limits(&self) -> &DecisionLimits {
        &LIMITS
    }

    fn provider_name(&self) -> &str {
        &self.provider_name
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lumen_core::decisions::format::parse;
    use lumen_core::decisions::Answer;

    fn req(body: &str) -> DecisionRequest {
        parse(body.as_bytes()).unwrap().1
    }

    fn enc(req: &DecisionRequest) -> String {
        let ids = wire_ids(req.questions());
        String::from_utf8(encode(req, "gemini-decision-2", &ids).unwrap()).unwrap()
    }

    #[test]
    fn structured_text_is_sent_as_strings() {
        let r = req(
            r#"{"model":"m","state":{"a":1},"questions":{"x y":{"type":"noul","instructions":{"q":"urgent?"},"criteria":{"true":{"k":"v"}}}}}"#,
        );
        assert_eq!(
            enc(&r),
            r#"{"model":"gemini-decision-2","input":"{\"a\":1}","questions":{"q0":{"type":"noul","instructions":"{\"q\":\"urgent?\"}","criteria":{"true_description":"{\"k\":\"v\"}","false_description":""}}}}"#
        );
    }

    #[test]
    fn levels_with_descriptions_and_boolean_choices_are_spelled_out() {
        let r = req(r#"{"model":"m","input":"x","questions":[
            {"type":"choice","instructions":"c","choices":[{"value":true},{"value":false,"description":"no"}]},
            {"type":"score","instructions":"s","levels":[{"label":"low"},{"label":"high","description":"very"}]}]}"#);
        assert_eq!(
            enc(&r),
            concat!(
                r#"{"model":"gemini-decision-2","input":"x","questions":{"#,
                r#""q0":{"type":"choice","instructions":"c","criteria":{"true":"","false":"no"}},"#,
                r#""q1":{"type":"score","instructions":"s","criteria":["low","high: very"]}}}"#
            )
        );
    }

    #[test]
    fn text_only_messages_are_one_string() {
        let r = req(r#"{"model":"m","input":[{"role":"user","content":[
            {"type":"input_text","text":"a"},{"type":"input_text","text":"b"}]}],
            "questions":[{"type":"predicate","instructions":"i"}]}"#);
        assert!(enc(&r).contains(r#""input":"a\n\nb""#), "{}", enc(&r));
    }

    #[test]
    fn decode_maps_usage_and_keeps_no_upstream_bytes() {
        let r = req(
            r#"{"model":"m","input":"x","questions":[{"type":"predicate","name":"u","instructions":"i"}]}"#,
        );
        let ids = wire_ids(r.questions());
        let body = br#"{"answers":{"q0":{"type":"noul","noul":0.01,"confidence":0.99}},"usage":{"total_input_tokens":42,"input_tokens_by_modality":[{"modality":"text","tokens":42}],"total_output_tokens":0,"total_tokens":42}}"#;
        let resp = decode(body, &r, &ids).unwrap();
        assert!(
            matches!(resp.answers[0], Answer::Predicate { probability } if (probability - 0.01).abs() < 1e-9)
        );
        assert_eq!(resp.usage.unwrap().input_tokens, 42);
        assert!(resp.upstream.is_none());
        assert_eq!(resp.model, "m");
    }

    #[test]
    fn malformed_usage_is_left_to_the_estimate() {
        let r = req(
            r#"{"model":"m","input":"x","questions":[{"type":"predicate","instructions":"i"}]}"#,
        );
        let ids = wire_ids(r.questions());
        for usage in ["", r#","usage":null"#, r#","usage":{"input_tokens":5}"#] {
            let body = format!(r#"{{"answers":{{"q0":{{"type":"noul","noul":0.5}}}}{usage}}}"#);
            assert!(
                decode(body.as_bytes(), &r, &ids).unwrap().usage.is_none(),
                "{usage}"
            );
        }
    }

    #[test]
    fn decode_errors_do_not_quote_answer_content() {
        let r = req(
            r#"{"model":"m","input":"x","questions":[{"type":"predicate","instructions":"i"}]}"#,
        );
        let ids = wire_ids(r.questions());
        for body in [
            r#"{"answers":{"q0":{"type":"noul","noul":"LEAKME"}}}"#,
            r#"{"answers":"LEAKME"}"#,
            r#"{"LEAKME":1}"#,
        ] {
            let err = decode(body.as_bytes(), &r, &ids).unwrap_err();
            assert!(!err.to_string().contains("LEAKME"), "{err}");
        }
    }

    #[test]
    fn only_base64_data_urls_without_parameters_are_sendable() {
        assert_eq!(
            base64_data_url("data:image/png;base64,QUJD"),
            Some(("image/png", "QUJD"))
        );
        for bad in [
            "data:image/png,QUJD",
            "data:image/jpeg;name=a.jpg;base64,QUJD",
            "data:;base64,QUJD",
            "https://example.com/a.png",
        ] {
            assert!(base64_data_url(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn one_sided_predicate_criteria_send_both_keys() {
        let r = req(
            r#"{"model":"m","state":"s","questions":{"q":{"type":"noul","instructions":"i","criteria":{"true":"yes"}}}}"#,
        );
        assert!(
            enc(&r).contains(r#""criteria":{"true_description":"yes","false_description":""}"#),
            "{}",
            enc(&r)
        );
    }

    #[test]
    fn safety_codes_are_content_filtered_only_as_error_code() {
        for code in SAFETY_CODES {
            let body = format!(r#"{{"error":{{"code":"{code}","message":"Request blocked"}}}}"#);
            assert!(
                matches!(
                    classify_error("google", 400, None, body.as_bytes()),
                    ProviderError::ContentFiltered { status: 400, .. }
                ),
                "{code}"
            );
        }
        // A 403 safety block is reported as the documented 400.
        assert!(matches!(
            classify_error("google", 403, None, br#"{"error":{"code":"safety"}}"#),
            ProviderError::ContentFiltered { status: 400, .. }
        ));
        // The word elsewhere (an echoed request, a message) is not a block.
        for body in [
            r#"{"error":{"code":400,"message":"safety"},"input":{"type":"safety"}}"#,
            r#"{"detail":[{"type":"safety","loc":["body"]}]}"#,
        ] {
            assert!(
                matches!(
                    classify_error("google", 400, None, body.as_bytes()),
                    ProviderError::Upstream { status: 400, .. }
                ),
                "{body}"
            );
        }
    }

    #[test]
    fn limits_follow_the_published_contract() {
        let one_option = req(
            r#"{"model":"m","state":"s","questions":{"q":{"type":"choice","instructions":"i","criteria":{"a":null}}}}"#,
        );
        assert!(LIMITS.check(&one_option, "google").is_err());
        let criteria_only = req(
            r#"{"model":"m","state":"s","questions":{"q":{"type":"noul","criteria":{"true":"yes"}}}}"#,
        );
        assert!(LIMITS.check(&criteria_only, "google").is_err());
        let one_level = req(
            r#"{"model":"m","state":"s","questions":{"q":{"type":"score","instructions":"i","criteria":["only"]}}}"#,
        );
        assert!(LIMITS.check(&one_level, "google").is_err());
        let qs: Vec<String> = (0..1001)
            .map(|i| format!(r#""q{i}":{{"type":"noul","instructions":"i"}}"#))
            .collect();
        let many = req(&format!(
            r#"{{"model":"m","state":"s","questions":{{{}}}}}"#,
            qs.join(",")
        ));
        assert!(LIMITS.check(&many, "google").is_err());
    }
}
