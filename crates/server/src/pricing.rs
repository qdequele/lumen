//! Per-model cost table (M5 §5.4b) - a consumer of the ADR 003 token counts.
//!
//! Prices come from the operator's config (`cost_per_1m_input`,
//! `cost_per_1m_output`, `cost_per_1k_searches`, `cost_per_image`,
//! `cost_per_minute`, `cost_per_page` on each
//! model). Two capabilities read their own price where a vendor sets one:
//! decision output (`cost_per_1m_decision_output`, free when unset) and the
//! image part of an image call's input (`cost_per_1m_image_input`, the input
//! price when unset); a per-image price may also follow the requested size
//! (`cost_per_image_by_size`). A model with
//! no configured price costs 0 - budgets then only bite on priced models,
//! which is the operator's deliberate choice.
//!
//! Prompt caching (ADR 003 amendment): the cache-read and cache-creation
//! parts of a call's input tokens have their own optional rates
//! (`cost_per_1m_cached_input`, `cost_per_1m_cache_write`). Each defaults to
//! the input rate, so a config that sets neither prices exactly as before.

use crate::config::Config;
use serde_json::{Map, Value};
use std::collections::HashMap;

/// Reserved output tokens for the pre-call budget estimate when the client
/// did not send `max_tokens` (the reservation is corrected to the real usage
/// after the call).
pub const DEFAULT_RESERVED_OUTPUT_TOKENS: u64 = 2_048;

/// Unit prices in USD (per token / per search unit).
#[derive(Debug, Clone, Copy, Default)]
struct ModelPrice {
    input_token: f64,
    /// Input tokens read from the provider's prompt cache.
    cached_input_token: f64,
    /// Input tokens written to the provider's prompt cache.
    cache_write_token: f64,
    output_token: f64,
    /// Output tokens of a decision call (ADR 013): free unless priced.
    decision_output_token: f64,
    /// Image input tokens of an image call.
    image_input_token: f64,
    search_unit: f64,
    /// One generated image (ADR 024).
    image: f64,
    /// One second of transcribed audio (ADR 026).
    audio_second: f64,
    /// One OCR'd page (ADR 027).
    page: f64,
}

/// Price lookup by client-facing model id.
#[derive(Debug, Default)]
pub struct CostTable {
    prices: HashMap<String, ModelPrice>,
    /// Per-image prices by lowercase requested size, for the models that set
    /// `cost_per_image_by_size`.
    image_sizes: HashMap<String, HashMap<String, f64>>,
}

/// The request fields that choose an image's size, across vendors.
const IMAGE_SIZE_FIELDS: &[&str] = &["image_size", "size", "resolution"];

/// The sizes an image request names, lowercase: every one of
/// [`IMAGE_SIZE_FIELDS`] it sets (at the top level or in OpenRouter's
/// `image_config`), and `<width>x<height>` when it sets either side.
fn requested_image_sizes(extra: &Map<String, Value>) -> Vec<String> {
    let show = |v: &Value| match v {
        Value::String(s) => s.trim().to_ascii_lowercase(),
        other => other.to_string(),
    };
    let set = |map: &Map<String, Value>, field: &str| -> Option<String> {
        map.get(field).filter(|v| !v.is_null()).map(show)
    };
    let mut sizes = Vec::new();
    for map in [
        Some(extra),
        extra.get("image_config").and_then(Value::as_object),
    ]
    .into_iter()
    .flatten()
    {
        sizes.extend(IMAGE_SIZE_FIELDS.iter().filter_map(|f| set(map, f)));
        let (width, height) = (set(map, "width"), set(map, "height"));
        if width.is_some() || height.is_some() {
            sizes.push(format!(
                "{}x{}",
                width.unwrap_or_default(),
                height.unwrap_or_default()
            ));
        }
    }
    sizes
}

impl CostTable {
    /// Build the table from every priced model in the config.
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        let mut prices = HashMap::new();
        let mut image_sizes = HashMap::new();
        for provider in &config.providers {
            for model in &provider.models {
                if !model.cost_per_image_by_size.is_empty() {
                    image_sizes.insert(
                        model.id.clone(),
                        model
                            .cost_per_image_by_size
                            .iter()
                            .map(|(size, price)| (size.trim().to_ascii_lowercase(), *price))
                            .collect(),
                    );
                }
                if model.cost_per_1m_input.is_none()
                    && model.cost_per_1m_cached_input.is_none()
                    && model.cost_per_1m_cache_write.is_none()
                    && model.cost_per_1m_output.is_none()
                    && model.cost_per_1m_decision_output.is_none()
                    && model.cost_per_1m_image_input.is_none()
                    && model.cost_per_1k_searches.is_none()
                    && model.cost_per_image.is_none()
                    && model.cost_per_minute.is_none()
                    && model.cost_per_page.is_none()
                {
                    continue;
                }
                // An unset cache rate is the input rate: no discount and no
                // surcharge the operator did not ask for.
                let input = model.cost_per_1m_input.unwrap_or(0.0);
                prices.insert(
                    model.id.clone(),
                    ModelPrice {
                        input_token: input / 1_000_000.0,
                        cached_input_token: model.cost_per_1m_cached_input.unwrap_or(input)
                            / 1_000_000.0,
                        cache_write_token: model.cost_per_1m_cache_write.unwrap_or(input)
                            / 1_000_000.0,
                        output_token: model.cost_per_1m_output.unwrap_or(0.0) / 1_000_000.0,
                        decision_output_token: model.cost_per_1m_decision_output.unwrap_or(0.0)
                            / 1_000_000.0,
                        image_input_token: model.cost_per_1m_image_input.unwrap_or(input)
                            / 1_000_000.0,
                        search_unit: model.cost_per_1k_searches.unwrap_or(0.0) / 1_000.0,
                        image: model.cost_per_image.unwrap_or(0.0),
                        audio_second: model.cost_per_minute.unwrap_or(0.0) / 60.0,
                        page: model.cost_per_page.unwrap_or(0.0),
                    },
                );
            }
        }
        Self {
            prices,
            image_sizes,
        }
    }

    /// Cost of a chat call (also correct for embeddings with
    /// `tokens_out = 0`), every input token at the input rate. Use
    /// [`token_cost_with_cache`](Self::token_cost_with_cache) when the
    /// upstream reported a cache breakdown.
    #[must_use]
    pub fn token_cost(&self, model: &str, tokens_in: u64, tokens_out: u64) -> f64 {
        self.token_cost_with_cache(model, tokens_in, tokens_out, None, None)
    }

    /// Cost of a chat call whose upstream reported how many of its input
    /// tokens were read from (`cached`) or written to (`cache_write`) the
    /// prompt cache.
    ///
    /// Both counts are subsets of `tokens_in` (OpenAI's
    /// `prompt_tokens_details.cached_tokens`; Anthropic's cache read and
    /// cache creation, which the provider layer already folds into the
    /// prompt count). They are charged at the model's cached-input and
    /// cache-write rates and the rest of `tokens_in` at the input rate. A
    /// breakdown larger than `tokens_in` is clamped, so the three parts
    /// always sum to `tokens_in` and a malformed upstream count can never
    /// produce a negative or inflated input.
    ///
    /// The result is bit-identical to [`token_cost`](Self::token_cost)
    /// whenever the breakdown cannot change the price: no cached or written
    /// token, or cache rates equal to the input rate (the default when none
    /// is configured).
    #[must_use]
    pub fn token_cost_with_cache(
        &self,
        model: &str,
        tokens_in: u64,
        tokens_out: u64,
        cached: Option<u64>,
        cache_write: Option<u64>,
    ) -> f64 {
        self.prices.get(model).map_or(0.0, |p| {
            let cached = cached.unwrap_or(0).min(tokens_in);
            let cache_write = cache_write.unwrap_or(0).min(tokens_in - cached);
            // A part priced at the input rate (no cache rate configured, or
            // one equal to it) or holding no token adds nothing a single
            // product does not already cover. Splitting the input anyway
            // would round three products instead of one and could land one
            // ULP away from `token_cost`, so the split is only made when it
            // changes the price.
            let same_rate = |rate: f64| rate.to_bits() == p.input_token.to_bits();
            let input = if (cached == 0 || same_rate(p.cached_input_token))
                && (cache_write == 0 || same_rate(p.cache_write_token))
            {
                to_f64(tokens_in) * p.input_token
            } else {
                let plain = tokens_in - cached - cache_write;
                to_f64(plain) * p.input_token
                    + to_f64(cached) * p.cached_input_token
                    + to_f64(cache_write) * p.cache_write_token
            };
            input + to_f64(tokens_out) * p.output_token
        })
    }

    /// Cost of a rerank call, billed in search units.
    #[must_use]
    pub fn search_cost(&self, model: &str, search_units: u64) -> f64 {
        self.prices
            .get(model)
            .map_or(0.0, |p| to_f64(search_units) * p.search_unit)
    }

    /// Cost of a `/v1/decisions` call. Decision models bill their input, so
    /// the output costs nothing unless the model sets
    /// `cost_per_1m_decision_output`; its chat output price never applies.
    #[must_use]
    pub fn decision_cost(&self, model: &str, tokens_in: u64, tokens_out: u64) -> f64 {
        self.prices.get(model).map_or(0.0, |p| {
            to_f64(tokens_in) * p.input_token + to_f64(tokens_out) * p.decision_output_token
        })
    }

    /// The token part of an image call's cost: `image_tokens_in` of its
    /// `tokens_in` (clamped to them) at the image input rate, the rest at the
    /// input rate.
    #[must_use]
    pub fn image_token_cost(
        &self,
        model: &str,
        tokens_in: u64,
        image_tokens_in: u64,
        tokens_out: u64,
    ) -> f64 {
        let image = image_tokens_in.min(tokens_in);
        self.prices.get(model).map_or(0.0, |p| {
            to_f64(tokens_in - image) * p.input_token
                + to_f64(image) * p.image_input_token
                + to_f64(tokens_out) * p.output_token
        })
    }

    /// The price of one image of a request whose other body fields are
    /// `extra` (ADR 024): `cost_per_image`, or the price of the size it names
    /// when the model prices sizes (the highest, if it names several).
    ///
    /// # Errors
    /// The sizes the model prices, when the request names another one:
    /// serving it would bill a price the operator never set.
    pub fn image_unit_price(&self, model: &str, extra: &Map<String, Value>) -> Result<f64, String> {
        let base = self.prices.get(model).map_or(0.0, |p| p.image);
        let Some(priced) = self.image_sizes.get(model) else {
            return Ok(base);
        };
        let mut price: Option<f64> = None;
        for size in requested_image_sizes(extra) {
            match priced.get(&size) {
                Some(p) => price = Some(price.map_or(*p, |q| q.max(*p))),
                None => {
                    let mut offered: Vec<&str> = priced.keys().map(String::as_str).collect();
                    offered.sort_unstable();
                    return Err(offered.join(", "));
                }
            }
        }
        Ok(price.unwrap_or(base))
    }

    /// The duration part of a speech-to-text call's cost (ADR 026): zero for
    /// a model priced by token only, or for a non-positive duration.
    #[must_use]
    pub fn audio_cost(&self, model: &str, seconds: f64) -> f64 {
        if !seconds.is_finite() || seconds <= 0.0 {
            return 0.0;
        }
        self.prices
            .get(model)
            .map_or(0.0, |p| seconds * p.audio_second)
    }

    /// The per-page part of an OCR call's cost (ADR 027, D10): zero for a
    /// model priced by token only.
    #[must_use]
    pub fn page_cost(&self, model: &str, pages: u64) -> f64 {
        self.prices
            .get(model)
            .map_or(0.0, |p| to_f64(pages) * p.page)
    }
}

/// Token counts are far below 2^53; the conversion is exact in practice.
#[allow(clippy::cast_precision_loss)]
fn to_f64(count: u64) -> f64 {
    count as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use figment::providers::{Format, Toml};
    use figment::Figment;

    fn table(toml: &str) -> CostTable {
        let config: Config = Figment::new()
            .merge(Toml::string(toml))
            .extract()
            .expect("valid config");
        CostTable::from_config(&config)
    }

    const PRICED: &str = r#"
        [[providers]]
        name = "openai"
        kind = "openai"
        [[providers.models]]
        id = "openai/gpt"
        capabilities = ["chat"]
        cost_per_1m_input = 2.0
        cost_per_1m_output = 10.0
        [[providers.models]]
        id = "openai/rr"
        capabilities = ["rerank"]
        cost_per_1k_searches = 2.0
    "#;

    #[test]
    fn chat_cost_combines_both_directions() {
        let t = table(PRICED);
        // 1M in at $2 + 100k out at $10 = 2 + 1 = 3.
        let cost = t.token_cost("openai/gpt", 1_000_000, 100_000);
        assert!((cost - 3.0).abs() < 1e-9, "{cost}");
    }

    const CACHE_PRICED: &str = r#"
        [[providers]]
        name = "anthropic"
        kind = "anthropic"
        [[providers.models]]
        id = "anthropic/claude"
        capabilities = ["chat"]
        cost_per_1m_input = 3.0
        cost_per_1m_output = 15.0
        cost_per_1m_cached_input = 0.3
        cost_per_1m_cache_write = 3.75
        [[providers.models]]
        id = "anthropic/read-only"
        capabilities = ["chat"]
        cost_per_1m_input = 3.0
        cost_per_1m_cached_input = 0.3
        [[providers.models]]
        id = "anthropic/cache-only"
        capabilities = ["chat"]
        cost_per_1m_cached_input = 0.3
    "#;

    #[test]
    fn cached_and_cache_write_tokens_have_their_own_rates() {
        let t = table(CACHE_PRICED);
        // 1M input: 200k plain at $3, 700k read at $0.30, 100k written at
        // $3.75, plus 100k out at $15.
        let cost = t.token_cost_with_cache(
            "anthropic/claude",
            1_000_000,
            100_000,
            Some(700_000),
            Some(100_000),
        );
        let expected = 0.6 + 0.21 + 0.375 + 1.5;
        assert!((cost - expected).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn unset_cache_rates_default_to_the_input_rate() {
        // No cache rate at all: the breakdown changes nothing.
        let t = table(PRICED);
        let flat = t.token_cost("openai/gpt", 1_000_000, 100_000);
        let with_breakdown = t.token_cost_with_cache(
            "openai/gpt",
            1_000_000,
            100_000,
            Some(600_000),
            Some(200_000),
        );
        assert_eq!(flat.to_bits(), with_breakdown.to_bits());

        // Bit for bit, not merely close: summing three partial products
        // rounds differently from one product (one ULP apart here).
        // 123457 plain + 654321 cached + 222223 written, at 2.5 per 1M.
        let t = table(
            r#"
            [[providers]]
            name = "openai"
            kind = "openai"
            [[providers.models]]
            id = "openai/gpt"
            capabilities = ["chat"]
            cost_per_1m_input = 2.5
            cost_per_1m_output = 10.0
        "#,
        );
        for tokens_out in [0, 100_000] {
            let flat = t.token_cost("openai/gpt", 1_000_001, tokens_out);
            let with_breakdown = t.token_cost_with_cache(
                "openai/gpt",
                1_000_001,
                tokens_out,
                Some(654_321),
                Some(222_223),
            );
            assert_eq!(flat.to_bits(), with_breakdown.to_bits());
        }
        // A breakdown that clamps to nothing is the flat cost too, whatever
        // the cache rates are.
        let t = table(CACHE_PRICED);
        let flat = t.token_cost("anthropic/claude", 1_000_001, 7);
        let zeroes = t.token_cost_with_cache("anthropic/claude", 1_000_001, 7, Some(0), Some(0));
        assert_eq!(flat.to_bits(), zeroes.to_bits());

        // Only the read rate set: written tokens stay at the input rate.
        let t = table(CACHE_PRICED);
        let cost = t.token_cost_with_cache(
            "anthropic/read-only",
            1_000_000,
            0,
            Some(500_000),
            Some(500_000),
        );
        assert!((cost - (0.15 + 1.5)).abs() < 1e-9, "{cost}");

        // A cache rate with no input rate is still a priced model.
        let cost =
            t.token_cost_with_cache("anthropic/cache-only", 1_000_000, 0, Some(1_000_000), None);
        assert!((cost - 0.3).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn no_breakdown_is_the_plain_token_cost() {
        let t = table(CACHE_PRICED);
        let plain = t.token_cost("anthropic/claude", 1_000_000, 100_000);
        assert!((plain - 4.5).abs() < 1e-9, "{plain}");
        let none = t.token_cost_with_cache("anthropic/claude", 1_000_000, 100_000, None, None);
        assert!((plain - none).abs() < 1e-12);
    }

    #[test]
    fn a_breakdown_larger_than_the_input_is_clamped() {
        let t = table(CACHE_PRICED);
        // 100 input tokens, but the upstream claims 80 read and 50 written:
        // 80 read, 20 written, nothing left at the plain rate.
        let cost = t.token_cost_with_cache("anthropic/claude", 100, 0, Some(80), Some(50));
        let expected = (80.0 * 0.3 + 20.0 * 3.75) / 1_000_000.0;
        assert!((cost - expected).abs() < 1e-12, "{cost}");
        // More cached than input: everything at the cached rate, never more.
        let cost = t.token_cost_with_cache("anthropic/claude", 100, 0, Some(500), Some(500));
        assert!((cost - 100.0 * 0.3 / 1_000_000.0).abs() < 1e-12, "{cost}");
    }

    #[test]
    fn audio_cost_is_per_minute_and_zero_when_unpriced() {
        let t = table(
            r#"
            [[providers]]
            name = "groq"
            kind = "groq"
            [[providers.models]]
            id = "groq/whisper"
            capabilities = ["speech_to_text"]
            cost_per_minute = 0.006
            [[providers.models]]
            id = "groq/chat"
            capabilities = ["chat"]
            "#,
        );
        assert!((t.audio_cost("groq/whisper", 90.0) - 0.009).abs() < 1e-12);
        assert!(t.audio_cost("groq/whisper", -1.0).abs() < f64::EPSILON);
        assert!(t.audio_cost("groq/chat", 90.0).abs() < f64::EPSILON);
        assert!(t.audio_cost("unknown", 90.0).abs() < f64::EPSILON);
    }

    #[test]
    fn page_cost_is_per_page_and_zero_when_unpriced() {
        let t = table(
            r#"
            [[providers]]
            name = "mistral"
            kind = "mistral"
            [[providers.models]]
            id = "mistral/ocr"
            capabilities = ["ocr"]
            modalities = ["image"]
            cost_per_page = 0.001
            [[providers.models]]
            id = "mistral/small"
            capabilities = ["chat"]
            cost_per_1m_input = 0.1
            "#,
        );
        assert!((t.page_cost("mistral/ocr", 3) - 0.003).abs() < 1e-12);
        // Priced by page only: tokens cost nothing.
        assert!(t.token_cost("mistral/ocr", 1_000, 1_000).abs() < f64::EPSILON);
        assert!(t.page_cost("mistral/small", 3).abs() < f64::EPSILON);
        assert!(t.page_cost("unknown", 3).abs() < f64::EPSILON);
    }

    #[test]
    fn image_price_is_per_image_and_zero_when_unpriced() {
        let t = table(
            r#"
            [[providers]]
            name = "xai"
            kind = "xai"
            api_key_env = "XAI_API_KEY"
            [[providers.models]]
            id = "xai/img"
            capabilities = ["image_generation"]
            cost_per_image = 0.04
            [[providers.models]]
            id = "xai/chat"
            capabilities = ["chat"]
            cost_per_1m_input = 1.0
            "#,
        );
        let unit = |model: &str| t.image_unit_price(model, &Map::new()).expect("a price");
        assert!((unit("xai/img") - 0.04).abs() < 1e-12);
        assert!(t.token_cost("xai/img", 1000, 1000).abs() < f64::EPSILON);
        assert!(unit("xai/chat").abs() < f64::EPSILON);
        assert!(unit("unknown").abs() < f64::EPSILON);
    }

    #[test]
    fn rerank_cost_uses_search_units() {
        let t = table(PRICED);
        let cost = t.search_cost("openai/rr", 500);
        assert!((cost - 1.0).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn unpriced_model_costs_zero() {
        let t = table(PRICED);
        assert!(t.token_cost("unknown", 1_000_000, 1_000_000).abs() < f64::EPSILON);
        assert!(t.search_cost("gpt", 10).abs() < f64::EPSILON);
    }
}
