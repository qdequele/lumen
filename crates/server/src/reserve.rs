//! What admission reserves for a request before anything is called.
//!
//! A hard budget holds only if a request reserves what it may really be
//! billed. The target that ends up serving is not known yet: a team key may
//! be refused and the platform's take over (the group's `fallback`), and a
//! virtual model may move on to a dearer target. So the reservation is the
//! dearest target of the chain that **the platform's keys may serve**, each
//! priced at its own model; a target only a team key can serve costs nothing
//! (ADR 018). The settlement then replaces it with what was served.

use lumen_providers::Registry;
use lumen_router::executor::Link;

use crate::byok::RequestKeys;

/// What one target is expected to use, or a whole request to reserve.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Estimate {
    /// Input and output tokens, debited to the tokens-per-minute window.
    pub tokens: u64,
    /// Cost in USD on the platform's key.
    pub cost: f64,
}

/// The reservation of a request over `links`, where `estimate` gives what
/// link `i`, serving the model of that id, may use. The tokens are the
/// largest of any target, whoever's key serves it: the TPM quota is a rate
/// limit, not a price.
pub fn dearest(
    keys: &RequestKeys,
    registry: &Registry,
    links: &[Link],
    estimate: impl Fn(usize, &str) -> Estimate,
) -> Estimate {
    links
        .iter()
        .enumerate()
        .fold(Estimate::default(), |max, (i, link)| {
            let one = estimate(i, &link.model_id);
            let billed = keys.platform_may_serve(registry, i, &link.provider_name);
            Estimate {
                tokens: max.tokens.max(one.tokens),
                cost: if billed {
                    max.cost.max(one.cost)
                } else {
                    max.cost
                },
            }
        })
}
