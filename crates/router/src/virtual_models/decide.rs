//! The per-request decide phase (ADR 014): walk a compiled virtual model and
//! flatten it into an ordered attempt list. Pure: no I/O, no locks; the only
//! input besides the table is the request's [`FactSource`] and one random
//! draw per `split`.

use std::collections::HashSet;
use std::sync::Arc;

use lumen_core::{Capability, GatewayError};
use lumen_providers::decisions::rerank::RerankTemplate;

use super::condition::FactSource;
use super::overrides::{
    apply_chain, effective_field, effective_output_caps, Overridable, Overrides, Preset,
};
use super::table::{Node, RoutingTable, Strategy, Target, VirtualModel};
use crate::triggers::{linear_escapes, Escape, Triggers};

/// One attempt: a foundation model plus what to do to the request and where
/// to go on failure.
#[derive(Clone)]
pub struct Attempt {
    /// The foundation model id (breaker key, `model_used`).
    pub model_id: String,
    /// The route to this leaf, e.g. `acme/chat>acme/eu>mistral-large`.
    pub path: String,
    /// Override levels, outermost first.
    pub overrides: Vec<Arc<Overrides>>,
    /// Rerank remap through a decision model, if any.
    pub remap: Option<Arc<RerankTemplate>>,
    /// Where to continue on failure, innermost first.
    pub escapes: Vec<Escape>,
}

// Manual Debug: never prints remap text.
impl std::fmt::Debug for Attempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Attempt")
            .field("model_id", &self.model_id)
            .field("path", &self.path)
            .field("overrides", &self.overrides.len())
            .field("remap", &self.remap.is_some())
            .field("escapes", &self.escapes)
            .finish()
    }
}

impl Attempt {
    /// A bare attempt on `model_id`. Its `path` stays empty: a route is only
    /// reported for a virtual-model request ([`Decision::route_of`]).
    fn plain(model_id: String) -> Self {
        Self {
            path: String::new(),
            model_id,
            overrides: Vec::new(),
            remap: None,
            escapes: Vec::new(),
        }
    }

    /// Apply this attempt's overrides to its own copy of the request.
    pub fn apply<R: Overridable>(&self, req: &mut R) {
        apply_chain(&self.overrides, req);
    }

    /// The value field `name` takes in this attempt's request, given its
    /// `current` value in the client request, without cloning the request.
    #[must_use]
    pub fn field(
        &self,
        name: &str,
        current: Option<serde_json::Value>,
    ) -> Option<serde_json::Value> {
        effective_field(&self.overrides, name, current)
    }

    /// The two spellings of the output cap, (`max_tokens`,
    /// `max_completion_tokens`), as this attempt's request carries them,
    /// given their values in the client request. They are resolved together
    /// because a `default` on either applies only when both are absent.
    #[must_use]
    pub fn output_caps(
        &self,
        max_tokens: Option<serde_json::Value>,
        max_completion_tokens: Option<serde_json::Value>,
    ) -> (Option<serde_json::Value>, Option<serde_json::Value>) {
        effective_output_caps(&self.overrides, max_tokens, max_completion_tokens)
    }
}

/// The outcome of the decide phase.
#[derive(Debug, Clone)]
pub struct Decision {
    /// The requested id when it is a virtual model.
    pub virtual_model: Option<String>,
    /// The requested virtual model's preset.
    pub preset: Option<Arc<Preset>>,
    /// Ordered attempts; never empty.
    pub attempts: Vec<Attempt>,
    /// The requested virtual model belongs to one account (ADR 022).
    pub account: bool,
}

impl Decision {
    /// A foundation id called directly.
    #[must_use]
    pub fn direct(model: &str) -> Self {
        Self {
            virtual_model: None,
            preset: None,
            attempts: vec![Attempt::plain(model.to_owned())],
            account: false,
        }
    }

    /// A plain chain with the default triggers.
    #[must_use]
    pub fn linear(ids: impl IntoIterator<Item = String>) -> Self {
        let mut attempts: Vec<Attempt> = ids.into_iter().map(Attempt::plain).collect();
        let n = attempts.len();
        for (i, a) in attempts.iter_mut().enumerate() {
            a.escapes = linear_escapes(i, n);
        }
        Self {
            virtual_model: None,
            preset: None,
            attempts,
            account: false,
        }
    }

    /// The first attempt's foundation id (pricing, timeouts, image checks).
    #[must_use]
    pub fn primary_model(&self) -> &str {
        self.attempts.first().map_or("", |a| a.model_id.as_str())
    }

    /// The route reported for the attempt that served, when a virtual model
    /// was requested.
    #[must_use]
    pub fn route_of(&self, index: usize) -> Option<&str> {
        self.virtual_model.as_ref()?;
        self.attempts.get(index).map(|a| a.path.as_str())
    }

    /// Drop the attempts whose `keep` entry is false (the primary is always
    /// kept) and rewire each escape to the next surviving attempt of the
    /// level that owns it. An escape whose level has no surviving attempt
    /// left is removed, never pointed at an outer level's attempt (which
    /// that outer level's own triggers guard).
    pub fn retain_mask(&mut self, keep: &[bool]) {
        self.retain(keep, true);
    }

    /// Like [`Decision::retain_mask`], but the primary is dropped too when
    /// its `keep` entry is false: the first surviving attempt becomes the
    /// primary (a decisions target incompatible with the request, ADR 017).
    /// A mask that keeps nothing changes nothing, so the decision is never
    /// left empty.
    pub fn retain_compatible(&mut self, keep: &[bool]) {
        let n = self.attempts.len();
        if (0..n).any(|i| keep.get(i).copied().unwrap_or(true)) {
            self.retain(keep, false);
        }
    }

    fn retain(&mut self, keep: &[bool], keep_primary: bool) {
        let n = self.attempts.len();
        let first = usize::from(keep_primary);
        if (first..n).all(|i| keep.get(i).copied().unwrap_or(true)) {
            return;
        }
        let kept: Vec<bool> = (0..n)
            .map(|i| (keep_primary && i == 0) || keep.get(i).copied().unwrap_or(true))
            .collect();
        let mut new_index = vec![usize::MAX; n];
        let mut count = 0;
        for i in 0..n {
            if kept[i] {
                new_index[i] = count;
                count += 1;
            }
        }
        // The first surviving attempt in `from..end`, renumbered.
        let resolve =
            |from: usize, end: usize| (from..end.min(n)).find(|&j| kept[j]).map(|j| new_index[j]);
        let old = std::mem::take(&mut self.attempts);
        for (i, mut attempt) in old.into_iter().enumerate() {
            if !kept[i] {
                continue;
            }
            let me = new_index[i];
            // Escapes are innermost first and levels nest, so the level
            // owning an escape ends where the next outer escape points (the
            // first attempt after it), or at the end of the list for the
            // outermost one. `chain` builds them that way and this rewiring
            // keeps it true, so a second pass sees the same bounds.
            let ends: Vec<usize> = (1..=attempt.escapes.len())
                .map(|k| attempt.escapes.get(k).map_or(n, |outer| outer.next))
                .collect();
            attempt.escapes = attempt
                .escapes
                .into_iter()
                .zip(ends)
                .filter_map(|(e, end)| {
                    resolve(e.next, end)
                        .filter(|&next| next > me)
                        .map(|next| Escape { on: e.on, next })
                })
                .collect();
            self.attempts.push(attempt);
        }
    }
}

impl RoutingTable {
    /// Decide the attempts for `model`. A foundation id (or an unknown one,
    /// which the registry then rejects) is a direct single attempt.
    ///
    /// # Errors
    /// [`GatewayError::UnsupportedCapability`] when `model` is a virtual
    /// model serving another capability.
    pub fn decide(
        &self,
        capability: Capability,
        model: &str,
        facts: &dyn FactSource,
        rng: &mut dyn FnMut() -> u64,
    ) -> Result<Decision, GatewayError> {
        match self.models.get(model) {
            Some(vm) => vm.decide(capability, facts, rng),
            None => Ok(Decision::direct(model)),
        }
    }
}

impl VirtualModel {
    /// Decide the attempts of a request to this virtual model (the lookup
    /// half of [`RoutingTable::decide`] already done by the caller).
    ///
    /// # Errors
    /// [`GatewayError::UnsupportedCapability`] when it serves another
    /// capability.
    pub fn decide(
        &self,
        capability: Capability,
        facts: &dyn FactSource,
        rng: &mut dyn FnMut() -> u64,
    ) -> Result<Decision, GatewayError> {
        if self.capability() != capability {
            return Err(GatewayError::UnsupportedCapability {
                model: self.id().to_owned(),
                capability,
            });
        }
        let base: Vec<Arc<Overrides>> = self
            .preset
            .as_ref()
            .and_then(|p| p.overrides().cloned())
            .into_iter()
            .collect();
        let attempts = flatten_model(self, facts, rng, "", &base);
        if self.account && attempts.is_empty() {
            // Every target this request reached was skipped (ADR 022): the
            // first missing one is the routing error, as the primary's miss
            // is for any virtual model.
            return Err(GatewayError::ModelNotFound(
                first_missing(self, &mut HashSet::new())
                    .unwrap_or(self.id())
                    .to_owned(),
            ));
        }
        Ok(Decision {
            virtual_model: Some(self.id().to_owned()),
            preset: self.preset.clone(),
            attempts,
            account: self.account,
        })
    }
}

/// Flatten `vm` into its ordered attempts for this request (`single`: the one target,
/// `switch`: the first matching one, `fallback` and `split`: a chain), extending
/// `prefix` into each attempt's path and passing `overrides` down.
fn flatten_model(
    vm: &VirtualModel,
    facts: &dyn FactSource,
    rng: &mut dyn FnMut() -> u64,
    prefix: &str,
    overrides: &[Arc<Overrides>],
) -> Vec<Attempt> {
    let path = if prefix.is_empty() {
        vm.id().to_owned()
    } else {
        format!("{prefix}>{}", vm.id())
    };
    match &vm.strategy {
        Strategy::Single => vm
            .targets
            .first()
            .map(|t| flatten_target(t, facts, rng, &path, overrides))
            .unwrap_or_default(),
        Strategy::Switch => vm
            .targets
            .iter()
            .find(|t| t.when.as_ref().is_none_or(|c| c.matches(facts)))
            .map(|t| flatten_target(t, facts, rng, &path, overrides))
            .unwrap_or_default(),
        Strategy::Fallback(on) => chain(
            vm.targets.iter().collect(),
            *on,
            facts,
            rng,
            &path,
            overrides,
        ),
        Strategy::Split { triggers, total } => {
            let r = rng() % (*total).max(1);
            chain(
                split_order(&vm.targets, r),
                *triggers,
                facts,
                rng,
                &path,
                overrides,
            )
        }
    }
}

/// The split pick for draw `r` (in `0..total`), then the other targets by
/// descending weight (ties keep declaration order).
fn split_order(targets: &[Target], r: u64) -> Vec<&Target> {
    let mut acc = 0;
    let picked = targets
        .iter()
        .position(|t| {
            acc += t.weight;
            r < acc
        })
        .unwrap_or(0);
    let mut rest: Vec<&Target> = targets
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != picked)
        .map(|(_, t)| t)
        .collect();
    rest.sort_by_key(|t| std::cmp::Reverse(t.weight));
    let mut order = Vec::with_capacity(targets.len());
    order.extend(targets.get(picked));
    order.extend(rest);
    order
}

/// Concatenate the attempts of `targets` in order; every attempt gets an escape on `on`
/// to the first attempt of the next target, unless no later target yields one (a
/// skipped account target, ADR 022, yields none). An escape therefore never points
/// past the end of its own list, so an outer level never inherits it.
fn chain(
    targets: Vec<&Target>,
    on: Triggers,
    facts: &dyn FactSource,
    rng: &mut dyn FnMut() -> u64,
    path: &str,
    overrides: &[Arc<Overrides>],
) -> Vec<Attempt> {
    // Flattened in order first (the same random draws as before), so the
    // attempts still to come are known when escapes are added.
    let lists: Vec<Vec<Attempt>> = targets
        .into_iter()
        .map(|t| flatten_target(t, facts, rng, path, overrides))
        .collect();
    let mut remaining: usize = lists.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(remaining);
    for list in lists {
        let base = out.len();
        let next = base + list.len();
        remaining -= list.len();
        for mut attempt in list {
            for escape in &mut attempt.escapes {
                escape.next += base;
            }
            if remaining > 0 {
                attempt.escapes.push(Escape { on, next });
            }
            out.push(attempt);
        }
    }
    out
}

/// Flatten one target: a foundation model becomes a single attempt carrying the
/// accumulated overrides and its remap, a virtual child is flattened recursively.
fn flatten_target(
    target: &Target,
    facts: &dyn FactSource,
    rng: &mut dyn FnMut() -> u64,
    path: &str,
    parent: &[Arc<Overrides>],
) -> Vec<Attempt> {
    let mut overrides = parent.to_vec();
    if let Some(level) = &target.overrides {
        overrides.push(level.clone());
    }
    match &target.node {
        Node::Foundation(id) => vec![Attempt {
            model_id: id.clone(),
            path: format!("{path}>{id}"),
            overrides,
            remap: target.remap.clone(),
            escapes: Vec::new(),
        }],
        // A tree of skipped targets only counts no attempt, so no limit bounds
        // its width: it is not walked.
        Node::Virtual(child) if child.attempts == 0 => Vec::new(),
        Node::Virtual(child) => flatten_model(child, facts, rng, path, &overrides),
        // A skipped account target (ADR 022) yields no attempt.
        Node::Missing(_) => Vec::new(),
    }
}

/// The first skipped target reachable from `vm`, depth first: the id a request
/// whose every attempt was skipped reports as unknown (ADR 022). Cold path.
/// `seen` holds the ids already searched, so a shared child is walked once. A
/// platform child is not searched: a platform table skips no target, and its
/// ids may repeat the account's.
fn first_missing<'a>(vm: &'a VirtualModel, seen: &mut HashSet<&'a str>) -> Option<&'a str> {
    vm.targets.iter().find_map(|t| match &t.node {
        Node::Missing(id) => Some(id.as_str()),
        Node::Virtual(child) if child.account && seen.insert(child.id()) => {
            first_missing(child, seen)
        }
        Node::Virtual(_) | Node::Foundation(_) => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::triggers::{Trigger, Triggers};
    use crate::virtual_models::table::FoundationIndex;
    use crate::virtual_models::VirtualModelConfig;
    use serde_json::Value;

    struct NoFacts {
        group: Option<&'static str>,
    }
    impl FactSource for NoFacts {
        fn group(&self) -> Option<&str> {
            self.group
        }
        fn metadata(&self, _: &str) -> Option<&Value> {
            None
        }
        fn has_images(&self) -> bool {
            false
        }
        fn has_tools(&self) -> bool {
            false
        }
        fn stream(&self) -> bool {
            false
        }
        fn input_tokens(&self) -> u64 {
            0
        }
        fn documents(&self) -> Option<u64> {
            None
        }
    }

    fn table(toml_text: &str) -> RoutingTable {
        #[derive(serde::Deserialize)]
        struct Doc {
            virtual_models: Vec<VirtualModelConfig>,
        }
        let doc: Doc = toml::from_str(toml_text).unwrap();
        let mut f = FoundationIndex::default();
        for id in ["a", "b", "c", "d"] {
            f.insert(id, vec![Capability::Chat], vec!["text".into()]);
        }
        RoutingTable::compile(&doc.virtual_models, &f).unwrap().0
    }

    fn decide(t: &RoutingTable, model: &str, group: Option<&'static str>, r: u64) -> Decision {
        let mut rng = || r;
        t.decide(Capability::Chat, model, &NoFacts { group }, &mut rng)
            .unwrap()
    }

    fn ids(d: &Decision) -> Vec<&str> {
        d.attempts.iter().map(|a| a.model_id.as_str()).collect()
    }

    #[test]
    fn a_foundation_id_is_a_direct_single_attempt() {
        let d = decide(&RoutingTable::default(), "gpt-4o", None, 0);
        assert_eq!(ids(&d), vec!["gpt-4o"]);
        assert!(d.virtual_model.is_none());
        assert_eq!(d.route_of(0), None);
    }

    #[test]
    fn fallback_is_a_linear_chain_with_paths() {
        let t = table(
            r#"
            [[virtual_models]]
            id = "v"
            capability = "chat"
            strategy = "fallback"
            targets = [{ model = "a" }, { model = "b" }]
        "#,
        );
        let d = decide(&t, "v", None, 0);
        assert_eq!(ids(&d), vec!["a", "b"]);
        assert_eq!(
            d.attempts[0].escapes,
            vec![Escape {
                on: Triggers::DEFAULT,
                next: 1
            }]
        );
        let got = &d.attempts[1].escapes;
        assert!(got.is_empty(), "{got:?}");
        assert_eq!(d.route_of(1), Some("v>b"));
    }

    #[test]
    fn split_failover_order_is_pick_then_weight_desc() {
        let t = table(
            r#"
            [[virtual_models]]
            id = "s"
            capability = "chat"
            strategy = "split"
            targets = [{ model = "a", weight = 10 }, { model = "b", weight = 60 }, { model = "c", weight = 30 }]
        "#,
        );
        // r in [0,10) picks a, [10,70) picks b, [70,100) picks c.
        assert_eq!(ids(&decide(&t, "s", None, 5)), vec!["a", "b", "c"]);
        assert_eq!(ids(&decide(&t, "s", None, 15)), vec!["b", "c", "a"]);
        assert_eq!(ids(&decide(&t, "s", None, 99)), vec!["c", "b", "a"]);
        assert_eq!(
            ids(&decide(&t, "s", None, 199)),
            vec!["c", "b", "a"],
            "r is taken modulo the total"
        );
    }

    #[test]
    fn switch_picks_the_first_match_or_the_default() {
        let t = table(
            r#"
            [[virtual_models]]
            id = "w"
            capability = "chat"
            strategy = "switch"
            targets = [{ when = { group = "eu" }, model = "a" }, { model = "b" }]
        "#,
        );
        assert_eq!(ids(&decide(&t, "w", Some("eu"), 0)), vec!["a"]);
        assert_eq!(ids(&decide(&t, "w", Some("us"), 0)), vec!["b"]);
        assert_eq!(ids(&decide(&t, "w", None, 0)), vec!["b"]);
    }

    #[test]
    fn nested_fallback_escapes_to_outer_level() {
        // outer: fallback(default) [inner, d]; inner: fallback(rate_limited) [a, b]
        let t = table(
            r#"
            [[virtual_models]]
            id = "outer"
            capability = "chat"
            strategy = "fallback"
            targets = [{ model = "inner" }, { model = "d" }]
            [[virtual_models]]
            id = "inner"
            capability = "chat"
            strategy = "fallback"
            fallback_on = ["rate_limited"]
            targets = [{ model = "a" }, { model = "b" }]
        "#,
        );
        let d = decide(&t, "outer", None, 0);
        assert_eq!(ids(&d), vec!["a", "b", "d"]);
        let rl = Triggers::from_list(&[Trigger::RateLimited]);
        // a: inner escape (rate limited -> b) first, then outer escape (default -> d).
        assert_eq!(
            d.attempts[0].escapes,
            vec![
                Escape { on: rl, next: 1 },
                Escape {
                    on: Triggers::DEFAULT,
                    next: 2
                }
            ]
        );
        assert_eq!(
            d.attempts[1].escapes,
            vec![Escape {
                on: Triggers::DEFAULT,
                next: 2
            }]
        );
        assert_eq!(d.route_of(0), Some("outer>inner>a"));
    }

    #[test]
    fn wrong_capability_is_lm_2002() {
        let t = table(
            r#"
            [[virtual_models]]
            id = "v"
            capability = "chat"
            strategy = "single"
            targets = [{ model = "a" }]
        "#,
        );
        let mut rng = || 0;
        let err = t
            .decide(Capability::Embed, "v", &NoFacts { group: None }, &mut rng)
            .unwrap_err();
        assert_eq!(err.code(), "LM-2002");
    }

    #[test]
    fn overrides_chain_outer_to_inner_with_the_preset_first() {
        let t = table(
            r#"
            [[virtual_models]]
            id = "outer"
            capability = "chat"
            strategy = "single"
            preset = { overrides = { set = { max_tokens = 1 } } }
            targets = [{ model = "inner", overrides = { set = { max_tokens = 2 } } }]
            [[virtual_models]]
            id = "inner"
            capability = "chat"
            strategy = "single"
            targets = [{ model = "a", overrides = { set = { max_tokens = 3 } } }]
        "#,
        );
        let d = decide(&t, "outer", None, 0);
        assert_eq!(d.attempts[0].overrides.len(), 3);
        let mut req: lumen_core::ChatRequest =
            serde_json::from_value(serde_json::json!({ "model": "m", "messages": [] })).unwrap();
        d.attempts[0].apply(&mut req);
        assert_eq!(req.max_tokens, Some(3));
        assert!(d.preset.is_some());
    }

    #[test]
    fn retain_keeping_everything_changes_nothing() {
        let mut d = Decision::linear(["a", "b", "c"].map(str::to_owned));
        let before: Vec<Vec<Escape>> = d.attempts.iter().map(|a| a.escapes.clone()).collect();
        d.retain_mask(&[true, true, true]);
        d.retain_mask(&[]);
        assert_eq!(ids(&d), vec!["a", "b", "c"]);
        let after: Vec<Vec<Escape>> = d.attempts.iter().map(|a| a.escapes.clone()).collect();
        assert_eq!(after, before);
    }

    #[test]
    fn retain_drops_attempts_and_rewires_escapes() {
        let mut d = Decision::linear(["a", "b", "c"].map(str::to_owned));
        d.retain_mask(&[true, false, true]);
        assert_eq!(ids(&d), vec!["a", "c"]);
        assert_eq!(
            d.attempts[0].escapes,
            vec![Escape {
                on: Triggers::DEFAULT,
                next: 1
            }]
        );
        let mut d = Decision::linear(["a", "b"].map(str::to_owned));
        d.retain_mask(&[true, false]);
        assert!(
            d.attempts[0].escapes.is_empty(),
            "an escape past the end is dropped"
        );
        let mut d = Decision::linear(["a", "b"].map(str::to_owned));
        d.retain_mask(&[false, true]);
        assert_eq!(ids(&d), vec!["a", "b"], "the primary is never removed");
    }

    #[test]
    fn retain_never_rewires_an_escape_out_of_its_own_level() {
        let t = table(
            r#"
            [[virtual_models]]
            id = "outer"
            capability = "chat"
            strategy = "fallback"
            fallback_on = ["provider_error"]
            targets = [{ model = "inner" }, { model = "d" }]

            [[virtual_models]]
            id = "inner"
            capability = "chat"
            strategy = "fallback"
            fallback_on = ["rate_limited"]
            targets = [{ model = "a" }, { model = "b" }, { model = "c" }]
            "#,
        );
        let rate_limited = Triggers::from_list(&[Trigger::RateLimited]);
        let provider_error = Triggers::from_list(&[Trigger::ProviderError]);
        let escape = |on, next| Escape { on, next };

        // b dropped: a's inner escape moves to c, still inside `inner`.
        let mut d = decide(&t, "outer", None, 0);
        assert_eq!(ids(&d), vec!["a", "b", "c", "d"]);
        d.retain_mask(&[true, false, true, true]);
        assert_eq!(ids(&d), vec!["a", "c", "d"]);
        assert_eq!(
            d.attempts[0].escapes,
            vec![escape(rate_limited, 1), escape(provider_error, 2)]
        );

        // b and c dropped: nothing of `inner` is left after a, so its
        // rate_limited escape goes away instead of pointing at d, which only
        // the outer level (provider_error) may reach.
        let mut d = decide(&t, "outer", None, 0);
        d.retain_mask(&[true, false, false, true]);
        assert_eq!(ids(&d), vec!["a", "d"]);
        assert_eq!(d.attempts[0].escapes, vec![escape(provider_error, 1)]);

        // Dropping in two passes (a registry miss, then an incompatible
        // decisions target) gives the same result.
        let mut d = decide(&t, "outer", None, 0);
        d.retain_mask(&[true, false, true, true]);
        d.retain_compatible(&[true, false, true]);
        assert_eq!(ids(&d), vec!["a", "d"]);
        assert_eq!(d.attempts[0].escapes, vec![escape(provider_error, 1)]);

        // d dropped: the outer escapes go, the inner ones stay.
        let mut d = decide(&t, "outer", None, 0);
        d.retain_mask(&[true, true, true, false]);
        assert_eq!(d.attempts[0].escapes, vec![escape(rate_limited, 1)]);
        assert_eq!(d.attempts[1].escapes, vec![escape(rate_limited, 2)]);
        assert_eq!(d.attempts[2].escapes, Vec::new());
    }

    #[test]
    fn retain_compatible_can_drop_the_primary() {
        let mut d = Decision::linear(["a", "b", "c"].map(str::to_owned));
        d.retain_compatible(&[false, true, true]);
        assert_eq!(ids(&d), vec!["b", "c"]);
        assert_eq!(
            d.attempts[0].escapes,
            vec![Escape {
                on: Triggers::DEFAULT,
                next: 1
            }]
        );
        let mut d = Decision::linear(["a", "b"].map(str::to_owned));
        d.retain_compatible(&[false, false]);
        assert_eq!(ids(&d), vec!["a", "b"], "a mask keeping nothing is ignored");
    }

    #[test]
    fn skipped_account_leaves_yield_no_attempt_and_all_skipped_is_lm_2001() {
        #[derive(serde::Deserialize)]
        struct Doc {
            virtual_models: Vec<VirtualModelConfig>,
        }
        let doc: Doc = toml::from_str(
            r#"
            [[virtual_models]]
            id = "team/x"
            capability = "chat"
            strategy = "fallback"
            targets = [ { model = "gone" }, { model = "a" }, { model = "also-gone" } ]

            [[virtual_models]]
            id = "team/none"
            capability = "chat"
            strategy = "single"
            targets = [ { model = "gone" } ]
        "#,
        )
        .unwrap();
        let mut f = FoundationIndex::default();
        f.insert("a", vec![Capability::Chat], vec!["text".into()]);
        let t = RoutingTable::compile_account(&doc.virtual_models, &f, &RoutingTable::default());
        let d = decide(&t, "team/x", None, 0);
        assert_eq!(ids(&d), ["a"]);
        assert!(d.account);
        // The trailing skipped target leaves no escape past the end.
        assert_eq!(d.attempts[0].escapes.len(), 0);
        let mut rng = || 0;
        let err = t
            .decide(
                Capability::Chat,
                "team/none",
                &NoFacts { group: None },
                &mut rng,
            )
            .unwrap_err();
        assert!(
            matches!(err, GatewayError::ModelNotFound(ref id) if id == "gone"),
            "{err:?}"
        );
    }

    #[test]
    fn a_nested_skipped_last_target_leaves_only_the_outer_escape() {
        #[derive(serde::Deserialize)]
        struct Doc {
            virtual_models: Vec<VirtualModelConfig>,
        }
        let doc: Doc = toml::from_str(
            r#"
            [[virtual_models]]
            id = "team/outer"
            capability = "chat"
            strategy = "fallback"
            fallback_on = ["timeout"]
            targets = [ { model = "team/inner" }, { model = "d" } ]

            [[virtual_models]]
            id = "team/inner"
            capability = "chat"
            strategy = "fallback"
            targets = [ { model = "a" }, { model = "gone" } ]
        "#,
        )
        .unwrap();
        let mut f = FoundationIndex::default();
        for id in ["a", "d"] {
            f.insert(id, vec![Capability::Chat], vec!["text".into()]);
        }
        let t = RoutingTable::compile_account(&doc.virtual_models, &f, &RoutingTable::default());
        let d = decide(&t, "team/outer", None, 0);
        assert_eq!(ids(&d), ["a", "d"]);
        // Only the outer `timeout` escape: a rate limit on `a` must not fall over.
        let escapes = &d.attempts[0].escapes;
        assert_eq!(escapes.len(), 1);
        assert_eq!(escapes[0].next, 1);
        assert!(escapes[0].on.contains(Trigger::Timeout));
        assert!(!escapes[0].on.contains(Trigger::RateLimited));
        assert_eq!(d.attempts[1].escapes.len(), 0);
    }

    /// Skipped targets count no attempt, so 8 nested fallbacks of 64 pass
    /// every limit: resolving one must not walk its 64^8 paths.
    #[test]
    fn a_wide_tree_of_skipped_targets_resolves_at_once() {
        use std::fmt::Write;
        #[derive(serde::Deserialize)]
        struct Doc {
            virtual_models: Vec<VirtualModelConfig>,
        }
        let mut doc = String::new();
        for level in 0..8 {
            let child = if level == 0 {
                "gone".to_owned()
            } else {
                format!("p{}", level - 1)
            };
            let targets = vec![format!("{{ model = \"{child}\" }}"); 64].join(", ");
            writeln!(
                doc,
                "[[virtual_models]]\nid = \"p{level}\"\ncapability = \"chat\"\n\
                 strategy = \"fallback\"\ntargets = [{targets}]"
            )
            .unwrap();
        }
        let doc: Doc = toml::from_str(&doc).unwrap();
        let table = RoutingTable::compile_account(
            &doc.virtual_models,
            &FoundationIndex::default(),
            &RoutingTable::default(),
        );
        let err = table
            .decide(Capability::Chat, "p7", &NoFacts { group: None }, &mut || 0)
            .unwrap_err();
        assert!(matches!(err, GatewayError::ModelNotFound(id) if id == "gone"));
    }
}
