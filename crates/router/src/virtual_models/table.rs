//! Compiling `[[virtual_models]]` into an immutable [`RoutingTable`]
//! (ADR 014). Every rule of the spec's load-time validation lives here, so a
//! boot, a hot reload and an admin write all reject the same configs with
//! the same messages.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use lumen_core::decisions::format::typesafe::MAX_SCORE_LEVELS;
use lumen_core::Capability;
use lumen_providers::decisions::rerank::{
    CompositeQuestion, RerankStrategy, RerankTemplate, DEFAULT_CHOICE_INSTRUCTIONS,
    DEFAULT_CRITERIA_FALSE, DEFAULT_CRITERIA_TRUE, DEFAULT_INSTRUCTIONS,
    DEFAULT_SCORE_INSTRUCTIONS, MAX_COMPOSITE_QUESTIONS,
};
use serde_json::Value;

use super::condition::Condition;
use super::config::{
    CriteriaConfig, RemapConfig, RemapStrategy, StrategyKind, TargetConfig, VirtualModelConfig,
};
use super::overrides::{Overrides, Preset};
use crate::triggers::Triggers;

/// Most virtual models on one path from a requested id to a foundation leaf.
pub const MAX_DEPTH: usize = 8;

/// Most attempts one request to a virtual model can flatten into. A
/// `fallback` or `split` counts the attempts of every target, a `switch` only
/// its largest branch (one branch is taken per request) and a foundation
/// target counts 1. Bounds the per-request decide work of a DAG that lists
/// the same child several times per level.
pub const MAX_ATTEMPTS: usize = 64;

/// Most targets one virtual model may list. `MAX_ATTEMPTS` does not bound a
/// `switch` (it counts only its largest branch), and every target's `when`
/// is scanned per request until one matches.
pub const MAX_TARGETS: usize = 64;

/// Most `regex` conditions across the targets of one virtual model: each is
/// compiled on every load and held in memory (see
/// [`REGEX_SIZE_LIMIT`](super::condition::REGEX_SIZE_LIMIT)).
pub const MAX_REGEXES: usize = 16;

/// What compilation needs to know about the foundation models.
#[derive(Debug, Clone, Default)]
pub struct FoundationIndex {
    models: HashMap<String, FoundationModel>,
}

#[derive(Debug, Clone)]
struct FoundationModel {
    capabilities: Vec<Capability>,
    modalities: Vec<String>,
}

impl FoundationIndex {
    /// Record one foundation model.
    pub fn insert(
        &mut self,
        id: impl Into<String>,
        capabilities: Vec<Capability>,
        modalities: Vec<String>,
    ) {
        self.models.insert(
            id.into(),
            FoundationModel {
                capabilities,
                modalities,
            },
        );
    }

    /// Whether `id` is a foundation model.
    #[must_use]
    pub fn contains(&self, id: &str) -> bool {
        self.models.contains_key(id)
    }

    /// Every foundation id.
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.models.keys().map(String::as_str)
    }
}

/// What kind of problem an account virtual model has (ADR 022).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProblemKind {
    /// A target no longer resolves; it is skipped at request time.
    Missing,
    /// The model breaks a rule (a limit, a capability) and is not served.
    Disabled,
    /// The id equals a platform id; the account's model wins for its keys.
    Shadows,
    /// Informational (a preset ignored through composition).
    Note,
}

/// One problem of an account virtual model, reported on the admin routes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// Its kind; every kind but [`ProblemKind::Note`] refuses a save.
    pub kind: ProblemKind,
    /// A human message (never preset or remap text).
    pub message: String,
}

/// A virtual-model config that failed validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("virtual model '{model}': {message}")]
pub struct RoutingConfigError {
    /// The virtual model at fault.
    pub model: String,
    /// What is wrong.
    pub message: String,
}

/// A compiled virtual model.
pub struct VirtualModel {
    pub(crate) config: VirtualModelConfig,
    pub(crate) strategy: Strategy,
    pub(crate) targets: Vec<Target>,
    pub(crate) preset: Option<Arc<Preset>>,
    modalities: Vec<String>,
    /// Most virtual models on any path from this one down to a foundation
    /// leaf, itself included (1 when every target is a foundation model).
    height: usize,
    /// Most attempts a request to this model flattens into (at most
    /// [`MAX_ATTEMPTS`]).
    pub(super) attempts: usize,
    /// Owned by one account (ADR 022), not by the platform.
    pub(crate) account: bool,
}

impl std::fmt::Debug for VirtualModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VirtualModel")
            .field("id", &self.config.id)
            .field("capability", &self.config.capability)
            .field("strategy", &self.config.strategy)
            .finish_non_exhaustive()
    }
}

impl VirtualModel {
    /// The chat preset of this virtual model, when it declares one. It depends
    /// only on the requested id, so a caller can read it before routing (its
    /// prompt counts toward the `input_tokens` fact).
    #[must_use]
    pub fn preset(&self) -> Option<&Arc<Preset>> {
        self.preset.as_ref()
    }

    /// The public id.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.config.id
    }
    /// The one capability it serves.
    #[must_use]
    pub fn capability(&self) -> Capability {
        self.config.capability
    }
    /// Operator description, if any.
    #[must_use]
    pub fn description(&self) -> Option<&str> {
        self.config.description.as_deref()
    }
    /// Whether `GET /v1/models` lists it.
    #[must_use]
    pub fn listed(&self) -> bool {
        self.config.listed
    }
    /// Input modalities every reachable leaf accepts.
    #[must_use]
    pub fn modalities(&self) -> &[String] {
        &self.modalities
    }
    /// Whether one account owns it (ADR 022).
    #[must_use]
    pub fn is_account(&self) -> bool {
        self.account
    }
}

pub(crate) enum Strategy {
    Single,
    Fallback(Triggers),
    Split { triggers: Triggers, total: u64 },
    Switch,
}

pub(crate) struct Target {
    pub(crate) node: Node,
    pub(crate) weight: u64,
    pub(crate) when: Option<Condition>,
    pub(crate) overrides: Option<Arc<Overrides>>,
    pub(crate) remap: Option<Arc<RerankTemplate>>,
}

pub(crate) enum Node {
    Foundation(String),
    Virtual(Arc<VirtualModel>),
    /// An account model's target that no longer resolves (ADR 022): it
    /// yields no attempt.
    Missing(String),
}

/// Every virtual model, compiled.
#[derive(Debug, Default)]
pub struct RoutingTable {
    pub(crate) models: HashMap<String, Arc<VirtualModel>>,
    order: Vec<Arc<VirtualModel>>,
    /// Account tables only: the problems of each model (ADR 022).
    problems: HashMap<String, Vec<Problem>>,
    /// Account tables only: ids that are declared but disabled, so a request
    /// for one never falls through to a platform model of the same id.
    disabled: HashSet<String>,
}

impl RoutingTable {
    /// Validate and compile `configs`. Returns the table and load warnings.
    ///
    /// # Errors
    /// The first [`RoutingConfigError`] found.
    pub fn compile(
        configs: &[VirtualModelConfig],
        foundation: &FoundationIndex,
    ) -> Result<(Self, Vec<String>), RoutingConfigError> {
        let mut by_id: HashMap<&str, &VirtualModelConfig> = HashMap::with_capacity(configs.len());
        for config in configs {
            let err = |message: String| RoutingConfigError {
                model: config.id.clone(),
                message,
            };
            validate_id(&config.id).map_err(err)?;
            if foundation.contains(&config.id) {
                return Err(err(
                    "collides with a foundation model of the same id (ids are one namespace)"
                        .to_owned(),
                ));
            }
            if by_id.insert(config.id.as_str(), config).is_some() {
                return Err(err("is declared twice".to_owned()));
            }
        }
        let dead = HashSet::new();
        let mut compiler = Compiler {
            by_id: &by_id,
            foundation,
            platform: None,
            dead: &dead,
            missing: Vec::new(),
            done: HashMap::new(),
            stack: Vec::new(),
        };
        let mut order = Vec::with_capacity(configs.len());
        for config in configs {
            order.push(compiler.compile(&config.id)?);
        }
        let warnings = preset_warnings(&order)
            .into_iter()
            .map(|(_, w)| w)
            .collect();
        let models = order
            .iter()
            .map(|m| (m.config.id.clone(), m.clone()))
            .collect();
        Ok((
            Self {
                models,
                order,
                ..Self::default()
            },
            warnings,
        ))
    }

    /// Compile one account's virtual models (ADR 022) over the platform:
    /// targets resolve to the account's own models first, then `platform`'s
    /// virtual models, then `foundation`. Never fails: a target that does
    /// not resolve (or no longer serves the capability) becomes a skipped
    /// leaf, and a model that breaks a rule is left out and reported
    /// [`ProblemKind::Disabled`]. Every problem is reported per model
    /// ([`problems`](Self::problems)); the admin write path refuses the
    /// ones a save introduces.
    #[must_use]
    pub fn compile_account(
        configs: &[VirtualModelConfig],
        foundation: &FoundationIndex,
        platform: &RoutingTable,
    ) -> Self {
        let mut problems: HashMap<String, Vec<Problem>> = HashMap::new();
        let mut push = |id: &str, kind: ProblemKind, message: String| {
            problems
                .entry(id.to_owned())
                .or_default()
                .push(Problem { kind, message });
        };
        // Ids that cannot be compiled at all: a bad id or a duplicate.
        let mut dead: HashSet<String> = HashSet::new();
        let mut seen: HashSet<&str> = HashSet::new();
        for config in configs {
            if let Err(message) = validate_id(&config.id) {
                push(&config.id, ProblemKind::Disabled, message);
                dead.insert(config.id.clone());
            } else if !seen.insert(config.id.as_str()) {
                // Only reachable through an out-of-band edit: the first copy
                // keeps being served.
                push(
                    &config.id,
                    ProblemKind::Note,
                    "is declared twice; only the first declaration is served".to_owned(),
                );
            }
            if foundation.contains(&config.id) || platform.get(&config.id).is_some() {
                push(
                    &config.id,
                    ProblemKind::Shadows,
                    format!(
                        "has the id of a platform model; this account's keys get this \
                         virtual model under '{}', every other key the platform's",
                        config.id
                    ),
                );
            }
        }
        // Compile; on an error, disable the model it names and start over.
        // An account holds a few dozen models at most, so the passes are
        // cheap, and each one disables a model, so they terminate.
        let (order, missing) = loop {
            let mut by_id: HashMap<&str, &VirtualModelConfig> = HashMap::new();
            for config in configs {
                if !dead.contains(&config.id) {
                    by_id.entry(config.id.as_str()).or_insert(config);
                }
            }
            let mut compiler = Compiler {
                by_id: &by_id,
                foundation,
                platform: Some(platform),
                dead: &dead,
                missing: Vec::new(),
                done: HashMap::new(),
                stack: Vec::new(),
            };
            let mut order = Vec::with_capacity(by_id.len());
            let mut failed = None;
            for config in configs {
                if !by_id
                    .get(config.id.as_str())
                    .is_some_and(|c| std::ptr::eq(*c, config))
                {
                    continue;
                }
                match compiler.compile(&config.id) {
                    Ok(model) => order.push(model),
                    Err(error) => {
                        failed = Some(error);
                        break;
                    }
                }
            }
            match failed {
                None => break (order, compiler.missing),
                Some(error) if by_id.contains_key(error.model.as_str()) => {
                    push(&error.model, ProblemKind::Disabled, error.message);
                    dead.insert(error.model);
                }
                // Unreachable (every error names a model being compiled);
                // serve nothing rather than loop.
                Some(error) => {
                    push(&error.model, ProblemKind::Disabled, error.message);
                    break (Vec::new(), Vec::new());
                }
            }
        };
        for (id, message) in missing {
            push(&id, ProblemKind::Missing, message);
        }
        for (id, message) in preset_warnings(&order) {
            push(&id, ProblemKind::Note, message);
        }
        let models = order
            .iter()
            .map(|m| (m.config.id.clone(), m.clone()))
            .collect();
        Self {
            models,
            order,
            problems,
            disabled: dead,
        }
    }

    /// The problems of account model `id` (ADR 022); empty for a platform
    /// table or a clean model.
    #[must_use]
    pub fn problems(&self, id: &str) -> &[Problem] {
        self.problems.get(id).map_or(&[], Vec::as_slice)
    }

    /// Whether `id` is declared in this account table but disabled.
    #[must_use]
    pub fn is_disabled(&self, id: &str) -> bool {
        self.disabled.contains(id)
    }

    /// A virtual model by id.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&Arc<VirtualModel>> {
        self.models.get(id)
    }

    /// Listed virtual models, in config order.
    pub fn listed(&self) -> impl Iterator<Item = &Arc<VirtualModel>> {
        self.order.iter().filter(|m| m.listed())
    }

    /// Whether no virtual model is configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// The fully resolved tree of `id`, for `GET /admin/config/virtual_models/{id}/plan`.
    /// In an account table a platform virtual target is a reference, never
    /// expanded (its presets and remaps are the platform's). A virtual model
    /// reached several times is expanded the first time only; the later
    /// targets carry `"repeated": true`.
    #[must_use]
    pub fn plan(&self, id: &str) -> Option<Value> {
        self.models.get(id).map(|m| plan_of(m, &mut HashSet::new()))
    }
}

struct Compiler<'a> {
    by_id: &'a HashMap<&'a str, &'a VirtualModelConfig>,
    foundation: &'a FoundationIndex,
    /// Account compile only (ADR 022): the platform's virtual models.
    platform: Option<&'a RoutingTable>,
    /// Account compile only: disabled account ids (a target naming one is
    /// skipped).
    dead: &'a HashSet<String>,
    /// Account compile only: `(model, message)` per skipped target.
    missing: Vec<(String, String)>,
    done: HashMap<String, Arc<VirtualModel>>,
    stack: Vec<String>,
}

impl Compiler<'_> {
    /// Compile virtual model `id` and, recursively, its virtual targets (memoised in
    /// `done`); an unknown id, a cycle, a bad shape or a breached nesting or attempt limit
    /// is an error.
    fn compile(&mut self, id: &str) -> Result<Arc<VirtualModel>, RoutingConfigError> {
        if let Some(done) = self.done.get(id) {
            return Ok(done.clone());
        }
        if let Some(pos) = self.stack.iter().position(|s| s == id) {
            let mut path = self.stack[pos..].to_vec();
            path.push(id.to_owned());
            return Err(RoutingConfigError {
                model: self.stack[pos].clone(),
                message: format!("cycle: {}", path.join(" -> ")),
            });
        }
        let err = |message: String| RoutingConfigError {
            model: id.to_owned(),
            message,
        };
        let Some(config) = self.by_id.get(id).copied() else {
            return Err(err("unknown virtual model".to_owned()));
        };
        validate_shape(config).map_err(err)?;

        // Bound the recursion before descending: a chain of thousands of
        // models would otherwise overflow the stack (an abort, not an error).
        // Reported on the outermost model of the path, as the height check
        // below does for memoised children.
        if self.stack.len() >= MAX_DEPTH {
            return Err(RoutingConfigError {
                model: self.stack[0].clone(),
                message: format!("nesting is deeper than {MAX_DEPTH} virtual models"),
            });
        }
        self.stack.push(id.to_owned());
        let mut targets = Vec::with_capacity(config.targets.len());
        let mut modalities: Option<Vec<String>> = None;
        for target in &config.targets {
            let (compiled, mods) = self.target(config, target)?;
            // A skipped target constrains nothing.
            if let Some(mods) = mods {
                modalities = Some(match modalities {
                    None => mods,
                    Some(acc) => acc.into_iter().filter(|m| mods.contains(m)).collect(),
                });
            }
            targets.push(compiled);
        }
        self.stack.pop();

        let regexes: usize = targets
            .iter()
            .filter_map(|t| t.when.as_ref())
            .map(Condition::regex_count)
            .sum();
        if regexes > MAX_REGEXES {
            return Err(err(format!(
                "holds {regexes} regex conditions; the limit is {MAX_REGEXES}"
            )));
        }

        // The height comes from the compiled children, so the depth limit
        // does not depend on the order the models are declared in.
        let height = 1 + targets
            .iter()
            .filter_map(|t| match &t.node {
                Node::Virtual(child) => Some(child.height),
                Node::Foundation(_) | Node::Missing(_) => None,
            })
            .max()
            .unwrap_or(0);
        if height > MAX_DEPTH {
            return Err(err(format!(
                "nesting is deeper than {MAX_DEPTH} virtual models"
            )));
        }
        let attempts = attempt_count(config.strategy, &targets);
        if attempts > MAX_ATTEMPTS {
            return Err(err(format!(
                "expands to {attempts} attempts per request; the limit is {MAX_ATTEMPTS}"
            )));
        }

        let triggers = config
            .fallback_on
            .as_deref()
            .map_or(Triggers::DEFAULT, Triggers::from_list);
        let strategy = match config.strategy {
            StrategyKind::Single => Strategy::Single,
            StrategyKind::Fallback => Strategy::Fallback(triggers),
            StrategyKind::Split => Strategy::Split {
                triggers,
                total: targets.iter().map(|t| t.weight).sum(),
            },
            StrategyKind::Switch => Strategy::Switch,
        };
        let preset = config
            .preset
            .as_ref()
            .map(Preset::compile)
            .transpose()
            .map_err(err)?
            .map(Arc::new);
        let model = Arc::new(VirtualModel {
            config: config.clone(),
            strategy,
            targets,
            preset,
            modalities: modalities.unwrap_or_default(),
            height,
            attempts,
            account: self.platform.is_some(),
        });
        self.done.insert(id.to_owned(), model.clone());
        Ok(model)
    }

    /// Compile one target of `parent`: a virtual child (compiled recursively, same
    /// capability required) or a foundation model (must serve the capability, or systemone
    /// with a remap on a rerank model). Returns it with its input modalities (`None` for
    /// a skipped target of an account model).
    fn target(&mut self, parent: &VirtualModelConfig, t: &TargetConfig) -> TargetResult {
        let capability = parent.capability;
        let err = |message: String| RoutingConfigError {
            model: parent.id.clone(),
            message: format!("target '{}': {message}", t.model),
        };
        let parts = Parts {
            weight: u64::from(t.weight.unwrap_or(0)),
            when: t
                .when
                .as_ref()
                .map(|w| Condition::compile(w, capability))
                .transpose()
                .map_err(err)?,
            overrides: t
                .overrides
                .as_ref()
                .map(|o| Overrides::compile(o, capability))
                .transpose()
                .map_err(err)?
                .map(Arc::new),
        };

        if self.by_id.contains_key(t.model.as_str()) {
            if t.remap.is_some() {
                return Err(err(
                    "a remap must point directly at a foundation model".to_owned()
                ));
            }
            let child = self.compile(&t.model)?;
            if child.capability() != capability {
                return Err(err(format!(
                    "serves {} but this virtual model serves {capability}",
                    child.capability()
                )));
            }
            return Ok(parts.virtual_target(child));
        }
        if self.platform.is_some() {
            if let Some(result) = self.platform_target(parent, t, &parts) {
                return result;
            }
        }
        self.foundation_target(parent, t, parts)
    }

    /// Account compile (ADR 022): a target naming a disabled account model or
    /// a platform virtual model. What the platform owns may change under the
    /// account, so a platform target that no longer fits is skipped
    /// (reported), never an error. `None` when it is neither.
    fn platform_target(
        &mut self,
        parent: &VirtualModelConfig,
        t: &TargetConfig,
        parts: &Parts,
    ) -> Option<TargetResult> {
        if self.dead.contains(&t.model) {
            return Some(self.skipped(
                parent,
                t,
                parts,
                "is a disabled virtual model of this account; it is skipped",
            ));
        }
        let child = self.platform.and_then(|p| p.get(&t.model))?;
        let capability = parent.capability;
        Some(if t.remap.is_some() {
            self.skipped(
                parent,
                t,
                parts,
                "is a platform virtual model, and a remap must point at a foundation model; \
                 it is skipped",
            )
        } else if child.capability() != capability {
            let message = format!(
                "serves {} but this virtual model serves {capability}; it is skipped",
                child.capability()
            );
            self.skipped(parent, t, parts, &message)
        } else {
            Ok(parts.clone().virtual_target(child.clone()))
        })
    }

    /// A foundation target: it must exist and serve the capability (or
    /// `decisions` under a remap). In an account compile a miss is skipped.
    fn foundation_target(
        &mut self,
        parent: &VirtualModelConfig,
        t: &TargetConfig,
        parts: Parts,
    ) -> TargetResult {
        let capability = parent.capability;
        let account = self.platform.is_some();
        let err = |message: String| RoutingConfigError {
            model: parent.id.clone(),
            message: format!("target '{}': {message}", t.model),
        };
        let Some(found) = self.foundation.models.get(&t.model) else {
            if account {
                return self.skipped(
                    parent,
                    t,
                    &parts,
                    "does not exist; it is skipped at request time",
                );
            }
            return Err(RoutingConfigError {
                model: parent.id.clone(),
                message: format!(
                    "unknown model '{}' (neither a foundation nor a virtual model)",
                    t.model
                ),
            });
        };
        let (remap, mods) = if let Some(remap) = &t.remap {
            if capability != Capability::Rerank {
                return Err(err(
                    "`remap` is only valid on a rerank virtual model".to_owned()
                ));
            }
            if !found.capabilities.contains(&Capability::Decisions) {
                if account {
                    return self.skipped(
                        parent,
                        t,
                        &parts,
                        "does not serve decisions (needed by its remap); it is skipped",
                    );
                }
                return Err(err("a remap target must serve decisions".to_owned()));
            }
            let template = compile_remap(remap).map_err(err)?;
            (Some(Arc::new(template)), vec!["text".to_owned()])
        } else {
            if !found.capabilities.contains(&capability) {
                if account {
                    let message = format!("does not serve {capability}; it is skipped");
                    return self.skipped(parent, t, &parts, &message);
                }
                return Err(err(format!("does not serve {capability}")));
            }
            (None, found.modalities.clone())
        };
        Ok((
            Target {
                node: Node::Foundation(t.model.clone()),
                weight: parts.weight,
                when: parts.when,
                overrides: parts.overrides,
                remap,
            },
            Some(mods),
        ))
    }

    /// A skipped account target (ADR 022): no attempt, reported on `parent`.
    #[allow(clippy::unnecessary_wraps)] // every caller returns it as a `TargetResult`
    fn skipped(
        &mut self,
        parent: &VirtualModelConfig,
        t: &TargetConfig,
        parts: &Parts,
        message: &str,
    ) -> TargetResult {
        self.missing
            .push((parent.id.clone(), format!("target '{}' {message}", t.model)));
        Ok((
            Target {
                node: Node::Missing(t.model.clone()),
                weight: parts.weight,
                when: parts.when.clone(),
                overrides: parts.overrides.clone(),
                remap: None,
            },
            None,
        ))
    }
}

/// A compiled target plus its input modalities (`None` when skipped).
type TargetResult = Result<(Target, Option<Vec<String>>), RoutingConfigError>;

/// The parts of a target compiled before its model is resolved.
#[derive(Clone)]
struct Parts {
    weight: u64,
    when: Option<Condition>,
    overrides: Option<Arc<Overrides>>,
}

impl Parts {
    /// A target on the virtual model `child`.
    fn virtual_target(self, child: Arc<VirtualModel>) -> (Target, Option<Vec<String>>) {
        let mods = child.modalities.clone();
        (
            Target {
                node: Node::Virtual(child),
                weight: self.weight,
                when: self.when,
                overrides: self.overrides,
                remap: None,
            },
            Some(mods),
        )
    }
}

/// Attempts a request flattens into, from the compiled (memoised) children.
/// Saturates so a wide DAG cannot overflow before the limit check.
fn attempt_count(strategy: StrategyKind, targets: &[Target]) -> usize {
    let each = targets.iter().map(|t| match &t.node {
        Node::Foundation(_) => 1,
        Node::Virtual(child) => child.attempts,
        Node::Missing(_) => 0,
    });
    match strategy {
        StrategyKind::Switch => each.max().unwrap_or(0),
        StrategyKind::Single | StrategyKind::Fallback | StrategyKind::Split => {
            each.fold(0, usize::saturating_add)
        }
    }
}

/// Longest virtual model id. Every attempt of a request carries the ids on its
/// path, so their length multiplies.
pub const MAX_ID_BYTES: usize = 255;

/// Check an id is non-empty, at most [`MAX_ID_BYTES`] long and uses only
/// `A-Z a-z 0-9 . _ : / -`.
fn validate_id(id: &str) -> Result<(), String> {
    if id.len() > MAX_ID_BYTES {
        return Err(format!("id must be at most {MAX_ID_BYTES} characters"));
    }
    let ok = !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '-'));
    if ok {
        Ok(())
    } else {
        Err("id must be non-empty and use only the characters A-Z a-z 0-9 . _ : / -".to_owned())
    }
}

/// Check a config's shape apart from its targets' contents: target count per strategy,
/// `weight` only under `split`, `when` on every `switch` target but the last,
/// `fallback_on`, `preset` (chat only) and `description`.
fn validate_shape(c: &VirtualModelConfig) -> Result<(), String> {
    let n = c.targets.len();
    let strategy = c.strategy.as_str();
    match c.strategy {
        StrategyKind::Single if n != 1 => {
            return Err("strategy `single` takes exactly 1 target".to_owned())
        }
        StrategyKind::Fallback | StrategyKind::Split | StrategyKind::Switch if n < 2 => {
            return Err(format!("strategy `{strategy}` takes at least 2 targets"))
        }
        _ => {}
    }
    if n > MAX_TARGETS {
        return Err(format!("lists {n} targets; the limit is {MAX_TARGETS}"));
    }
    for (i, t) in c.targets.iter().enumerate() {
        match (c.strategy, t.weight) {
            (StrategyKind::Split, None | Some(0)) => {
                return Err("every split target needs a weight > 0".to_owned())
            }
            (StrategyKind::Split, Some(_)) | (_, None) => {}
            (_, Some(_)) => return Err("`weight` is only valid under strategy `split`".to_owned()),
        }
        let last = i + 1 == n;
        match (c.strategy, t.when.is_some(), last) {
            (StrategyKind::Switch, false, false) => {
                return Err("every switch target but the last needs a `when`".to_owned())
            }
            (StrategyKind::Switch, true, true) => {
                return Err(
                    "the last switch target is the default and must not have a `when`".to_owned(),
                )
            }
            (StrategyKind::Switch, _, _) | (_, false, _) => {}
            (_, true, _) => return Err("`when` is only valid under strategy `switch`".to_owned()),
        }
    }
    if let Some(list) = &c.fallback_on {
        if !matches!(c.strategy, StrategyKind::Fallback | StrategyKind::Split) {
            return Err(
                "`fallback_on` is only valid under strategy `fallback` or `split`".to_owned(),
            );
        }
        if list.is_empty() {
            return Err("`fallback_on` must not be empty (omit it for the defaults)".to_owned());
        }
    }
    if c.preset.is_some() && c.capability != Capability::Chat {
        return Err("`preset` is only valid on a chat virtual model".to_owned());
    }
    if c.description
        .as_deref()
        .is_some_and(|d| d.trim().is_empty())
    {
        return Err("`description` must not be blank".to_owned());
    }
    Ok(())
}

/// Whether `s` is present but empty or whitespace-only (an absent value is not blank).
fn is_blank(s: Option<&str>) -> bool {
    s.is_some_and(|t| t.trim().is_empty())
}

/// Fill the yes/no criteria of a remap question with the defaults.
fn resolve_criteria(c: Option<&CriteriaConfig>) -> Result<(String, String), String> {
    let yes = c.and_then(|c| c.yes.as_deref());
    let no = c.and_then(|c| c.no.as_deref());
    if is_blank(yes) || is_blank(no) {
        return Err("remap criteria must not be blank".to_owned());
    }
    Ok((
        yes.unwrap_or(DEFAULT_CRITERIA_TRUE).to_owned(),
        no.unwrap_or(DEFAULT_CRITERIA_FALSE).to_owned(),
    ))
}

/// Compile a rerank remap into a template: blank fields, fields foreign to its
/// strategy and out-of-range `levels` or `questions` are errors, defaults fill the rest.
fn compile_remap(r: &RemapConfig) -> Result<RerankTemplate, String> {
    if is_blank(r.context.as_deref()) || is_blank(r.instructions.as_deref()) {
        return Err("remap fields must not be blank".to_owned());
    }
    let strategy_name = match r.strategy {
        RemapStrategy::Predicate => "predicate",
        RemapStrategy::Score => "score",
        RemapStrategy::Composite => "composite",
        RemapStrategy::Choice => "choice",
    };
    let reject = |present: bool, field: &str| {
        if present {
            Err(format!(
                "`{field}` is not valid for strategy `{strategy_name}`"
            ))
        } else {
            Ok(())
        }
    };
    let instructions = |default: &str| r.instructions.clone().unwrap_or_else(|| default.to_owned());

    let strategy = match r.strategy {
        RemapStrategy::Predicate => {
            reject(r.levels.is_some(), "levels")?;
            reject(r.questions.is_some(), "questions")?;
            let (criteria_true, criteria_false) = resolve_criteria(r.criteria.as_ref())?;
            RerankStrategy::Predicate {
                instructions: instructions(DEFAULT_INSTRUCTIONS),
                criteria_true,
                criteria_false,
            }
        }
        RemapStrategy::Score => {
            reject(r.criteria.is_some(), "criteria")?;
            reject(r.questions.is_some(), "questions")?;
            let levels = r.levels.clone().ok_or("strategy `score` needs `levels`")?;
            if !(2..=MAX_SCORE_LEVELS).contains(&levels.len()) {
                return Err(format!(
                    "`levels` must hold 2 to {MAX_SCORE_LEVELS} entries"
                ));
            }
            if levels.iter().any(|l| l.trim().is_empty()) {
                return Err("`levels` must not contain blank entries".to_owned());
            }
            RerankStrategy::Score {
                instructions: instructions(DEFAULT_SCORE_INSTRUCTIONS),
                levels,
            }
        }
        RemapStrategy::Composite => {
            reject(r.instructions.is_some(), "instructions")?;
            reject(r.criteria.is_some(), "criteria")?;
            reject(r.levels.is_some(), "levels")?;
            let questions = r
                .questions
                .as_ref()
                .ok_or("strategy `composite` needs `questions`")?;
            if !(1..=MAX_COMPOSITE_QUESTIONS).contains(&questions.len()) {
                return Err(format!(
                    "`questions` must hold 1 to {MAX_COMPOSITE_QUESTIONS} entries"
                ));
            }
            let mut compiled = Vec::with_capacity(questions.len());
            for q in questions {
                if q.instructions.trim().is_empty() {
                    return Err("composite question instructions must not be blank".to_owned());
                }
                if !q.weight.is_finite() || q.weight <= 0.0 {
                    return Err("composite question weight must be a finite number > 0".to_owned());
                }
                let (criteria_true, criteria_false) = resolve_criteria(q.criteria.as_ref())?;
                compiled.push(CompositeQuestion {
                    instructions: q.instructions.clone(),
                    criteria_true,
                    criteria_false,
                    weight: q.weight,
                });
            }
            RerankStrategy::Composite {
                questions: compiled,
            }
        }
        RemapStrategy::Choice => {
            reject(r.criteria.is_some(), "criteria")?;
            reject(r.levels.is_some(), "levels")?;
            reject(r.questions.is_some(), "questions")?;
            RerankStrategy::Choice {
                instructions: instructions(DEFAULT_CHOICE_INSTRUCTIONS),
            }
        }
    };
    Ok(RerankTemplate {
        context: r.context.clone(),
        strategy,
    })
}

/// One `(model, warning)` per virtual model whose preset is ignored because another
/// virtual model reaches it as a target (presets apply only to the requested id).
fn preset_warnings(order: &[Arc<VirtualModel>]) -> Vec<(String, String)> {
    let mut warnings = Vec::new();
    for parent in order {
        for target in &parent.targets {
            if let Node::Virtual(child) = &target.node {
                // A platform model's preset is the platform's business.
                if child.preset.is_some() && child.account == parent.account {
                    warnings.push((
                        child.id().to_owned(),
                        format!(
                        "the preset on virtual model '{}' is ignored when it is reached through \
                         '{}' (presets apply only to the requested id)",
                        child.id(),
                        parent.id()
                    ),
                    ));
                }
            }
        }
    }
    warnings
}

/// The resolved tree of `model` as JSON: its config with each target marked `virtual`
/// (and carrying its nested `plan`), plus the effective `fallback_on` for `fallback`
/// and `split`.
///
/// `expanded` holds the ids already expanded: the limits count one branch of
/// a `switch`, so a tree of shared children can have 64^8 paths, and only
/// expanding each model once keeps the plan no larger than its configs.
fn plan_of<'a>(model: &'a VirtualModel, expanded: &mut HashSet<&'a str>) -> Value {
    let mut head = serde_json::to_value(&model.config).unwrap_or(Value::Null);
    let targets: Vec<Value> = model
        .config
        .targets
        .iter()
        .zip(&model.targets)
        .map(|(cfg, compiled)| {
            let mut entry = serde_json::to_value(cfg).unwrap_or(Value::Null);
            if let Value::Object(map) = &mut entry {
                match &compiled.node {
                    // An account never sees a platform model's tree (ADR 022).
                    Node::Virtual(child) if model.account && !child.account => {
                        map.insert("virtual".to_owned(), Value::Bool(true));
                        map.insert("platform".to_owned(), Value::Bool(true));
                    }
                    Node::Virtual(child) => {
                        map.insert("virtual".to_owned(), Value::Bool(true));
                        if expanded.insert(child.id()) {
                            map.insert("plan".to_owned(), plan_of(child, expanded));
                        } else {
                            map.insert("repeated".to_owned(), Value::Bool(true));
                        }
                    }
                    Node::Foundation(_) => {
                        map.insert("virtual".to_owned(), Value::Bool(false));
                    }
                    Node::Missing(_) => {
                        map.insert("virtual".to_owned(), Value::Bool(false));
                        map.insert("missing".to_owned(), Value::Bool(true));
                    }
                }
            }
            entry
        })
        .collect();
    if let Value::Object(map) = &mut head {
        map.insert("targets".to_owned(), Value::Array(targets));
        if let Strategy::Fallback(t) | Strategy::Split { triggers: t, .. } = &model.strategy {
            map.insert(
                "fallback_on".to_owned(),
                serde_json::to_value(t.to_list()).unwrap_or(Value::Null),
            );
        }
    }
    head
}

#[cfg(test)]
mod tests {
    use super::*;

    fn foundation() -> FoundationIndex {
        let mut f = FoundationIndex::default();
        f.insert(
            "gpt-4o",
            vec![Capability::Chat],
            vec!["text".into(), "image".into()],
        );
        f.insert("claude", vec![Capability::Chat], vec!["text".into()]);
        f.insert(
            "rerank-english",
            vec![Capability::Rerank],
            vec!["text".into()],
        );
        f.insert("jev", vec![Capability::Decisions], vec!["text".into()]);
        f
    }

    fn compile(toml_text: &str) -> Result<(RoutingTable, Vec<String>), RoutingConfigError> {
        #[derive(serde::Deserialize)]
        struct Doc {
            virtual_models: Vec<VirtualModelConfig>,
        }
        let doc: Doc = toml::from_str(toml_text).unwrap();
        RoutingTable::compile(&doc.virtual_models, &foundation())
    }

    fn err(toml_text: &str) -> String {
        compile(toml_text).map(|_| ()).unwrap_err().to_string()
    }

    #[test]
    fn an_account_model_over_a_limit_is_disabled_not_served() {
        #[derive(serde::Deserialize)]
        struct Doc {
            virtual_models: Vec<VirtualModelConfig>,
        }
        let doc: Doc = toml::from_str(&switch_toml(MAX_TARGETS, |i| {
            format!("{{ group = \"g{i}\" }}")
        }))
        .unwrap();
        let table = RoutingTable::compile_account(
            &doc.virtual_models,
            &foundation(),
            &RoutingTable::default(),
        );
        assert!(table.get("w").is_none());
        assert!(table.is_disabled("w"));
        assert!(table
            .problems("w")
            .iter()
            .any(|p| p.kind == ProblemKind::Disabled && p.message.contains("limit is 64")));
    }

    #[test]
    fn a_valid_composed_table_compiles() {
        let (table, warnings) = compile(
            r#"
            [[virtual_models]]
            id = "acme/chat"
            capability = "chat"
            strategy = "switch"
            targets = [ { when = { group = "eu" }, model = "acme/eu" }, { model = "gpt-4o" } ]

            [[virtual_models]]
            id = "acme/eu"
            capability = "chat"
            strategy = "split"
            listed = false
            targets = [ { model = "gpt-4o", weight = 80 }, { model = "claude", weight = 20 } ]
        "#,
        )
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            table.get("acme/chat").unwrap().capability(),
            Capability::Chat
        );
        assert_eq!(table.listed().count(), 1);
        // modalities are the intersection over reachable leaves
        assert_eq!(
            table.get("acme/eu").unwrap().modalities(),
            &["text".to_owned()]
        );
    }

    #[test]
    fn shape_errors() {
        let base = |strategy: &str, targets: &str| {
            format!(
            "[[virtual_models]]\nid = \"v\"\ncapability = \"chat\"\nstrategy = \"{strategy}\"\ntargets = {targets}\n")
        };
        assert!(
            err(&base("single", r#"[{model="gpt-4o"},{model="claude"}]"#)).contains("exactly 1")
        );
        assert!(err(&base("fallback", r#"[{model="gpt-4o"}]"#)).contains("at least 2"));
        assert!(err(&base(
            "split",
            r#"[{model="gpt-4o",weight=1},{model="claude"}]"#
        ))
        .contains("weight > 0"));
        assert!(err(&base(
            "fallback",
            r#"[{model="gpt-4o",weight=1},{model="claude"}]"#
        ))
        .contains("only valid under strategy `split`"));
        assert!(
            err(&base("switch", r#"[{model="gpt-4o"},{model="claude"}]"#))
                .contains("needs a `when`")
        );
        assert!(err(&base(
            "switch",
            r#"[{model="gpt-4o",when={stream=true}},{model="claude",when={stream=false}}]"#
        ))
        .contains("default"));
        assert!(err(&base(
            "fallback",
            r#"[{model="gpt-4o",when={stream=true}},{model="claude"}]"#
        ))
        .contains("only valid under strategy `switch`"));
    }

    /// `len` single-strategy chat models `v0 -> v1 -> ... -> gpt-4o`.
    fn chain_toml(len: usize, reverse: bool) -> String {
        let mut blocks: Vec<String> = (0..len)
            .map(|i| {
                let target = if i + 1 == len {
                    "gpt-4o".to_owned()
                } else {
                    format!("v{}", i + 1)
                };
                format!(
                    "[[virtual_models]]\nid = \"v{i}\"\ncapability = \"chat\"\nstrategy = \"single\"\ntargets = [{{ model = \"{target}\" }}]\n"
                )
            })
            .collect();
        if reverse {
            blocks.reverse();
        }
        blocks.concat()
    }

    #[test]
    fn reference_capability_cycle_and_depth_errors() {
        assert!(err(r#"
            [[virtual_models]]
            id = "v"
            capability = "chat"
            strategy = "single"
            targets = [{ model = "ghost" }]
        "#)
        .contains("unknown model 'ghost'"));
        assert!(err(r#"
            [[virtual_models]]
            id = "v"
            capability = "chat"
            strategy = "single"
            targets = [{ model = "rerank-english" }]
        "#)
        .contains("does not serve chat"));
        let cycle = err(r#"
            [[virtual_models]]
            id = "a"
            capability = "chat"
            strategy = "single"
            targets = [{ model = "b" }]
            [[virtual_models]]
            id = "b"
            capability = "chat"
            strategy = "single"
            targets = [{ model = "a" }]
        "#);
        assert!(cycle.contains("cycle: a -> b -> a"), "{cycle}");

        // The limit is on the longest path, whatever the declaration order.
        for reverse in [false, true] {
            let too_deep = err(&chain_toml(9, reverse));
            assert!(too_deep.contains("deeper than 8"), "{too_deep}");
            assert!(compile(&chain_toml(8, reverse)).is_ok());
        }
    }

    #[test]
    fn a_very_long_chain_is_rejected_without_overflowing_the_stack() {
        for reverse in [false, true] {
            let too_deep = err(&chain_toml(2_000, reverse));
            assert!(too_deep.contains("deeper than 8"), "{too_deep}");
        }
    }

    /// `depth` levels of `fallback` models, each listing the level below
    /// `width` times; the bottom level lists `gpt-4o` `width` times.
    fn fan_out_toml(depth: usize, width: usize) -> String {
        (0..depth)
            .map(|i| {
                let target = if i + 1 == depth {
                    "gpt-4o".to_owned()
                } else {
                    format!("l{}", i + 1)
                };
                let targets = vec![format!("{{ model = \"{target}\" }}"); width].join(", ");
                format!(
                    "[[virtual_models]]\nid = \"l{i}\"\ncapability = \"chat\"\nstrategy = \"fallback\"\ntargets = [{targets}]\n"
                )
            })
            .collect::<Vec<String>>()
            .concat()
    }

    #[test]
    fn the_flattened_attempt_count_is_capped() {
        // 4 x 4 x 4 = 64 attempts: exactly the limit.
        assert!(compile(&fan_out_toml(3, 4)).is_ok());
        // 4^4 = 256 attempts.
        let e = err(&fan_out_toml(4, 4));
        assert!(e.contains("virtual model 'l0'"), "{e}");
        assert!(
            e.contains("expands to 256 attempts per request; the limit is 64"),
            "{e}"
        );
        // A switch takes one branch, so it counts its largest branch only.
        let switch = format!(
            "{}[[virtual_models]]\nid = \"w\"\ncapability = \"chat\"\nstrategy = \"switch\"\n\
             targets = [{{ when = {{ group = \"a\" }}, model = \"l0\" }}, {{ when = {{ group = \"b\" }}, model = \"l0\" }}, {{ model = \"l0\" }}]\n",
            fan_out_toml(3, 4)
        );
        assert!(compile(&switch).is_ok());
        // A fallback over the same 64-attempt child twice is 128.
        let doubled = format!(
            "{}[[virtual_models]]\nid = \"f\"\ncapability = \"chat\"\nstrategy = \"fallback\"\n\
             targets = [{{ model = \"l0\" }}, {{ model = \"l0\" }}]\n",
            fan_out_toml(3, 4)
        );
        assert!(err(&doubled).contains("expands to 128 attempts"));
    }

    /// A `switch` over `targets` conditional branches plus the default.
    fn switch_toml(targets: usize, when: impl Fn(usize) -> String) -> String {
        let mut branches: Vec<String> = (0..targets)
            .map(|i| format!("{{ when = {}, model = \"gpt-4o\" }}", when(i)))
            .collect();
        branches.push("{ model = \"claude\" }".to_owned());
        format!(
            "[[virtual_models]]\nid = \"w\"\ncapability = \"chat\"\nstrategy = \"switch\"\n\
             targets = [{}]\n",
            branches.join(", ")
        )
    }

    #[test]
    fn switch_targets_and_regexes_are_capped_per_virtual_model() {
        let by_group = |i: usize| format!("{{ group = \"g{i}\" }}");
        // MAX_ATTEMPTS counts a switch's largest branch only, so it never
        // bounded the number of branches.
        assert!(compile(&switch_toml(MAX_TARGETS - 1, by_group)).is_ok());
        let e = err(&switch_toml(MAX_TARGETS, by_group));
        assert!(e.contains("lists 65 targets; the limit is 64"), "{e}");

        let by_regex = |i: usize| format!("{{ group = {{ regex = \"^g{i}-[0-9]+$\" }} }}");
        assert!(compile(&switch_toml(MAX_REGEXES, by_regex)).is_ok());
        let e = err(&switch_toml(MAX_REGEXES + 1, by_regex));
        assert!(
            e.contains("holds 17 regex conditions; the limit is 16"),
            "{e}"
        );
        // An expensive pattern is the existing validation error, naming the
        // target.
        let e = err(&switch_toml(1, |_| {
            "{ group = { regex = '\\p{L}{50}' } }".to_owned()
        }));
        assert!(
            e.contains("virtual model 'w': target 'gpt-4o'") && e.contains("too expensive"),
            "{e}"
        );
    }

    #[test]
    fn namespace_and_id_errors() {
        assert!(err(r#"
            [[virtual_models]]
            id = "gpt-4o"
            capability = "chat"
            strategy = "single"
            targets = [{ model = "claude" }]
        "#)
        .contains("collides with a foundation model"));
        assert!(err(r#"
            [[virtual_models]]
            id = "bad id!"
            capability = "chat"
            strategy = "single"
            targets = [{ model = "claude" }]
        "#)
        .contains("characters"));
    }

    #[test]
    fn remap_rules() {
        let (table, _) = compile(r#"
            [[virtual_models]]
            id = "acme/rerank"
            capability = "rerank"
            strategy = "fallback"
            targets = [ { model = "jev", remap = { strategy = "score", levels = ["no", "partly", "yes"] } },
                        { model = "rerank-english" } ]
        "#).unwrap();
        assert!(table.get("acme/rerank").is_some());

        let e = |remap: &str| {
            err(&format!(
                r#"
            [[virtual_models]]
            id = "r"
            capability = "rerank"
            strategy = "single"
            targets = [{{ model = "jev", remap = {remap} }}]
        "#
            ))
        };
        assert!(e(r#"{ strategy = "score" }"#).contains("levels"));
        assert!(e(r#"{ strategy = "score", levels = ["only"] }"#).contains("2 to 10"));
        assert!(e(r#"{ strategy = "predicate", levels = ["a","b"] }"#)
            .contains("not valid for strategy `predicate`"));
        // The ADR 013 name is an alias.
        assert!(e(r#"{ strategy = "noul", levels = ["a","b"] }"#)
            .contains("not valid for strategy `predicate`"));
        assert!(e(r#"{ strategy = "composite" }"#).contains("questions"));
        assert!(e(
            r#"{ strategy = "composite", questions = [{ instructions = "q", weight = 0.0 }] }"#
        )
        .contains("weight"));
        assert!(e(r#"{ instructions = " " }"#).contains("blank"));
        assert!(err(r#"
            [[virtual_models]]
            id = "r"
            capability = "rerank"
            strategy = "single"
            targets = [{ model = "rerank-english", remap = {} }]
        "#)
        .contains("must serve decisions"));
        assert!(err(r#"
            [[virtual_models]]
            id = "c"
            capability = "chat"
            strategy = "single"
            targets = [{ model = "gpt-4o", remap = {} }]
        "#)
        .contains("only valid on a rerank"));
    }

    #[test]
    fn a_noul_remap_compiles_to_a_predicate() {
        for name in ["noul", "predicate"] {
            let (table, _) = compile(&format!(
                r#"
            [[virtual_models]]
            id = "r"
            capability = "rerank"
            strategy = "single"
            targets = [{{ model = "jev", remap = {{ strategy = "{name}" }} }}]
        "#
            ))
            .unwrap();
            let vm = table.get("r").unwrap();
            let template = vm.targets[0].remap.as_ref().unwrap();
            assert_eq!(template.strategy.name(), "predicate", "{name}");
            assert!(matches!(
                &template.strategy,
                RerankStrategy::Predicate { instructions, .. } if instructions == DEFAULT_INSTRUCTIONS
            ));
        }
    }

    #[test]
    fn presets_reached_through_composition_warn() {
        let (_, warnings) = compile(
            r#"
            [[virtual_models]]
            id = "outer"
            capability = "chat"
            strategy = "single"
            targets = [{ model = "inner" }]
            [[virtual_models]]
            id = "inner"
            capability = "chat"
            strategy = "single"
            preset = { system_prompt = "P" }
            targets = [{ model = "gpt-4o" }]
        "#,
        )
        .unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("inner") && warnings[0].contains("outer"));
    }

    #[test]
    fn plan_expands_references_and_shows_default_triggers() {
        let (table, _) = compile(
            r#"
            [[virtual_models]]
            id = "outer"
            capability = "chat"
            strategy = "fallback"
            targets = [{ model = "inner" }, { model = "claude" }]
            [[virtual_models]]
            id = "inner"
            capability = "chat"
            strategy = "single"
            targets = [{ model = "gpt-4o" }]
        "#,
        )
        .unwrap();
        let plan = table.plan("outer").unwrap();
        assert_eq!(
            plan["fallback_on"],
            serde_json::json!(["provider_error", "rate_limited", "timeout", "circuit_open"])
        );
        assert_eq!(plan["targets"][0]["virtual"], serde_json::json!(true));
        assert_eq!(
            plan["targets"][0]["plan"]["targets"][0]["model"],
            serde_json::json!("gpt-4o")
        );
        assert_eq!(plan["targets"][1]["virtual"], serde_json::json!(false));
    }

    /// `MAX_DEPTH` nested switches, each listing the one below it 64 times:
    /// 64^8 paths, all within every limit (a switch counts one branch).
    fn nested_switches() -> String {
        use std::fmt::Write;
        let mut doc = String::new();
        for level in 0..MAX_DEPTH {
            let child = if level == 0 {
                "gpt-4o".to_owned()
            } else {
                format!("p{}", level - 1)
            };
            write!(
                doc,
                "[[virtual_models]]\nid = \"p{level}\"\ncapability = \"chat\"\n\
                 strategy = \"switch\"\ntargets = ["
            )
            .unwrap();
            for i in 1..MAX_TARGETS {
                write!(
                    doc,
                    "{{ when = {{ group = \"g{i}\" }}, model = \"{child}\" }}, "
                )
                .unwrap();
            }
            writeln!(doc, "{{ model = \"{child}\" }}]").unwrap();
        }
        doc
    }

    #[test]
    fn an_id_is_bounded() {
        let model = |id: &str| {
            format!(
                "[[virtual_models]]\nid = \"{id}\"\ncapability = \"chat\"\n\
                 strategy = \"single\"\ntargets = [{{ model = \"gpt-4o\" }}]"
            )
        };
        assert!(compile(&model(&"a".repeat(MAX_ID_BYTES))).is_ok());
        assert!(err(&model(&"a".repeat(MAX_ID_BYTES + 1))).contains("at most 255"));
    }

    #[test]
    fn plan_expands_a_repeated_model_once() {
        let (table, _) = compile(&nested_switches()).unwrap();
        let plan = table.plan("p7").unwrap();
        let targets = plan["targets"].as_array().unwrap();
        assert_eq!(targets.len(), MAX_TARGETS);
        assert_eq!(targets[0]["plan"]["id"], "p6");
        assert!(targets[0].get("repeated").is_none());
        for target in &targets[1..] {
            assert_eq!(target["virtual"], true);
            assert_eq!(target["repeated"], true);
            assert!(target.get("plan").is_none());
        }
        // Eight models of 64 targets, not 64^8.
        assert!(plan.to_string().len() < 200_000);
    }

    fn configs(toml_text: &str) -> Vec<VirtualModelConfig> {
        #[derive(serde::Deserialize)]
        struct Doc {
            virtual_models: Vec<VirtualModelConfig>,
        }
        toml::from_str::<Doc>(toml_text).unwrap().virtual_models
    }

    fn platform() -> RoutingTable {
        compile(
            r#"
            [[virtual_models]]
            id = "lumen/chat"
            capability = "chat"
            strategy = "fallback"
            targets = [ { model = "gpt-4o" }, { model = "claude" } ]
            preset = { system_prompt = "platform secret prompt" }
        "#,
        )
        .unwrap()
        .0
    }

    fn kinds(table: &RoutingTable, id: &str) -> Vec<ProblemKind> {
        table.problems(id).iter().map(|p| p.kind).collect()
    }

    #[test]
    fn an_account_model_targets_its_own_platform_and_foundation_models() {
        let platform = platform();
        let table = RoutingTable::compile_account(
            &configs(
                r#"
                [[virtual_models]]
                id = "team/fast"
                capability = "chat"
                strategy = "fallback"
                targets = [ { model = "team/inner" }, { model = "lumen/chat" }, { model = "gpt-4o" } ]

                [[virtual_models]]
                id = "team/inner"
                capability = "chat"
                strategy = "single"
                targets = [ { model = "claude" } ]
            "#,
            ),
            &foundation(),
            &platform,
        );
        let fast = table.get("team/fast").unwrap();
        assert!(fast.is_account());
        assert_eq!(table.problems("team/fast"), []);
        // The platform tree is a reference: its preset never shows.
        let plan = table.plan("team/fast").unwrap();
        assert_eq!(plan["targets"][1]["platform"], true);
        assert!(plan["targets"][1].get("plan").is_none());
        assert!(!plan.to_string().contains("platform secret prompt"));
        // Its own child is expanded.
        assert_eq!(plan["targets"][0]["plan"]["id"], "team/inner");
        // Platform attempts count: 1 + 2 + 1.
        assert_eq!(fast.attempts, 4);
    }

    #[test]
    fn a_vanished_platform_target_is_a_skipped_leaf_not_an_error() {
        let table = RoutingTable::compile_account(
            &configs(
                r#"
                [[virtual_models]]
                id = "team/fast"
                capability = "chat"
                strategy = "fallback"
                targets = [ { model = "gone/model" }, { model = "lumen/gone" }, { model = "gpt-4o" } ]

                [[virtual_models]]
                id = "team/rr"
                capability = "rerank"
                strategy = "single"
                targets = [ { model = "gpt-4o" } ]
            "#,
            ),
            &foundation(),
            &platform(),
        );
        assert_eq!(
            kinds(&table, "team/fast"),
            [ProblemKind::Missing, ProblemKind::Missing]
        );
        // A target that no longer serves the capability is skipped too.
        assert_eq!(kinds(&table, "team/rr"), [ProblemKind::Missing]);
        let plan = table.plan("team/fast").unwrap();
        assert_eq!(plan["targets"][0]["missing"], true);
        assert_eq!(plan["targets"][2]["virtual"], false);
        assert!(plan["targets"][2].get("missing").is_none());
    }

    #[test]
    fn a_platform_id_is_shadowed_and_reported() {
        let table = RoutingTable::compile_account(
            &configs(
                r#"
                [[virtual_models]]
                id = "lumen/chat"
                capability = "chat"
                strategy = "single"
                targets = [ { model = "claude" } ]
            "#,
            ),
            &foundation(),
            &platform(),
        );
        assert_eq!(kinds(&table, "lumen/chat"), [ProblemKind::Shadows]);
        assert!(table.get("lumen/chat").unwrap().is_account());
    }

    #[test]
    fn a_rule_broken_by_the_platform_disables_only_that_model() {
        // 40 attempts on the platform; the account model doubles it.
        let wide: Vec<String> = (0..40)
            .map(|_| "{ model = \"gpt-4o\" }".to_owned())
            .collect();
        let platform = compile(&format!(
            r#"
            [[virtual_models]]
            id = "lumen/wide"
            capability = "chat"
            strategy = "fallback"
            targets = [ {} ]
        "#,
            wide.join(", ")
        ))
        .unwrap()
        .0;
        let table = RoutingTable::compile_account(
            &configs(
                r#"
                [[virtual_models]]
                id = "team/double"
                capability = "chat"
                strategy = "fallback"
                targets = [ { model = "lumen/wide" }, { model = "lumen/wide" } ]

                [[virtual_models]]
                id = "team/uses-double"
                capability = "chat"
                strategy = "fallback"
                targets = [ { model = "team/double" }, { model = "claude" } ]

                [[virtual_models]]
                id = "team/ok"
                capability = "chat"
                strategy = "single"
                targets = [ { model = "claude" } ]
            "#,
            ),
            &foundation(),
            &platform,
        );
        assert_eq!(kinds(&table, "team/double"), [ProblemKind::Disabled]);
        assert!(table.get("team/double").is_none());
        assert!(table.is_disabled("team/double"));
        assert_eq!(kinds(&table, "team/uses-double"), [ProblemKind::Missing]);
        assert!(table.get("team/uses-double").is_some());
        assert_eq!(table.problems("team/ok"), []);
    }
}
