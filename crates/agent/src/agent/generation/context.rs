//! The read-only snapshot one generation-policy round sees (issue #466).
//!
//! A policy is given the *decision inputs*, never the request: identifiers,
//! counts, the current values with their provenance, and what the host allows
//! this round. There is no message content, no prompt text, no tool definition
//! and no credential in here, and building this snapshot clones nothing from
//! the conversation - a large history costs the same as an empty one, which is
//! what keeps context construction off the serialization path.

use std::collections::BTreeSet;

use react::llm::{ActionIntent, ApiMode, LlmRequest, ReasoningEffort};

/// A generation parameter a policy may speak about.
///
/// Deliberately a closed set: the merge, the validator and the write-back all
/// match on it, so a policy cannot reach a field that is not listed here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Param {
    /// Sampling temperature.
    Temperature,
    /// Reasoning effort, decided independently of the temperature.
    ReasoningEffort,
}

impl Param {
    /// Every parameter a first-phase policy may advise on.
    pub const ALL: [Param; 2] = [Param::Temperature, Param::ReasoningEffort];

    /// The stable audit/wire name.
    pub fn as_str(&self) -> &'static str {
        match self {
            Param::Temperature => "temperature",
            Param::ReasoningEffort => "reasoning_effort",
        }
    }

    /// Parse the audit name back into a parameter.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "temperature" => Some(Param::Temperature),
            "reasoning_effort" => Some(Param::ReasoningEffort),
            _ => None,
        }
    }
}

impl std::fmt::Display for Param {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where a parameter's current value came from.
///
/// The merge rules depend on this: a value the reader set outranks any policy,
/// while a value the host defaulted may be replaced once Adaptive exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamSource {
    /// The reader set it (a workspace setting or the composer): locked, a
    /// policy may never overwrite it.
    UserExplicit,
    /// The host's own configuration in force, such as the coding default.
    HostDefault,
    /// Nothing was sent: the provider/model's own default applies.
    ModelDefault,
    /// An earlier policy decision on this request.
    Policy,
}

impl ParamSource {
    /// The stable audit name.
    pub fn as_str(&self) -> &'static str {
        match self {
            ParamSource::UserExplicit => "user-explicit",
            ParamSource::HostDefault => "host-default",
            ParamSource::ModelDefault => "model-default",
            ParamSource::Policy => "policy",
        }
    }

    /// Whether a policy may replace a value from this source.
    ///
    /// `UserExplicit` is the only source that beats a policy, and it is also
    /// the lock the validator enforces; the rest are defaults the host owns.
    pub fn is_locked(&self) -> bool {
        matches!(self, ParamSource::UserExplicit)
    }
}

/// What the host knows about one model's acceptance of a parameter.
///
/// `Unknown` is the default because nothing in this repository declares
/// per-model parameter support yet, and the issue is explicit that unknown
/// capability must read as "cannot be set dynamically", never as a guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Capability {
    /// The model accepts the parameter.
    Supported,
    /// The model rejects the parameter.
    Unsupported,
    /// Nothing declares the parameter either way.
    #[default]
    Unknown,
}

impl Capability {
    /// The stable audit name.
    pub fn as_str(&self) -> &'static str {
        match self {
            Capability::Supported => "supported",
            Capability::Unsupported => "unsupported",
            Capability::Unknown => "unknown",
        }
    }
}

/// The capability snapshot for the model this request targets.
///
/// Per **model**, not per provider: two models behind one provider do not share
/// parameter support, so the provider name can never stand in for this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModelCapabilities {
    /// Whether the model accepts a sampling temperature.
    pub temperature: Capability,
    /// Whether the model accepts a reasoning-effort value.
    pub reasoning_effort: Capability,
}

impl ModelCapabilities {
    /// A snapshot declaring both parameters settable by the host.
    pub const SUPPORTED: ModelCapabilities = ModelCapabilities {
        temperature: Capability::Supported,
        reasoning_effort: Capability::Supported,
    };

    /// The capability recorded for `param`.
    pub fn of(&self, param: Param) -> Capability {
        match param {
            Param::Temperature => self.temperature,
            Param::ReasoningEffort => self.reasoning_effort,
        }
    }

    /// Fold in what the request itself proves: a parameter it already carries
    /// is one the host sends, so the model accepts it.
    ///
    /// Only an `Unknown` is upgraded - an explicit `Unsupported` from the host
    /// stands, because a declaration outranks an inference.
    pub fn with_sent(self, temperature: bool, reasoning_effort: bool) -> Self {
        let upgrade = |declared: Capability, sent: bool| match (declared, sent) {
            (Capability::Unknown, true) => Capability::Supported,
            (declared, _) => declared,
        };
        Self {
            temperature: upgrade(self.temperature, temperature),
            reasoning_effort: upgrade(self.reasoning_effort, reasoning_effort),
        }
    }
}

/// One parameter's current value together with its provenance.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reading<T> {
    /// The value the request carries, or none when nothing is sent.
    pub value: Option<T>,
    /// Where that value came from.
    pub source: ParamSource,
}

impl<T> Reading<T> {
    /// A reading with an explicit source.
    pub fn new(value: Option<T>, source: ParamSource) -> Self {
        Self { value, source }
    }

    /// Nothing was sent, so the provider's own default applies.
    pub fn unsent() -> Self {
        Self {
            value: None,
            source: ParamSource::ModelDefault,
        }
    }
}

/// The facts the host knows and the request does not carry.
///
/// Provenance and capability live in the host's configuration, so they are
/// supplied beside the request rather than read out of it.
#[derive(Debug, Clone, Default)]
pub struct RequestFacts {
    /// Provenance of the temperature in the request.
    pub temperature_source: Option<ParamSource>,
    /// Provenance of the reasoning effort in the request.
    pub reasoning_effort_source: Option<ParamSource>,
    /// Capabilities of the model this request targets.
    pub capabilities: ModelCapabilities,
    /// The parameters this round may adjust.
    pub allowed: BTreeSet<Param>,
    /// The configuration version these rules came from.
    pub config_version: u64,
    /// Messages already in the session, as a count only.
    pub history_messages: usize,
}

/// The read-only, minimal snapshot one policy round sees.
#[derive(Debug, Clone, PartialEq)]
pub struct PolicyContext {
    /// Correlation id joining this decision to the send it shaped.
    pub request_id: Option<String>,
    /// The agent (app) name.
    pub agent: String,
    /// The model identifier on the wire.
    pub model: String,
    /// The protocol the request will use.
    pub api_mode: ApiMode,
    /// Current sampling temperature and its provenance.
    pub temperature: Reading<f32>,
    /// Current reasoning effort and its provenance.
    pub reasoning_effort: Reading<ReasoningEffort>,
    /// The parameters this round may adjust.
    pub allowed: Vec<Param>,
    /// What the host knows about this model's parameter support.
    ///
    /// A parameter the request already carries reads as `Supported` (the host
    /// is sending it, so the model takes it); one it does not carry keeps the
    /// host's declaration, and `Unknown` means "not known to be settable",
    /// which the validator treats as "do not set it".
    pub capabilities: ModelCapabilities,
    /// What the host classified this turn as asking for, when it did.
    pub intent: ActionIntent,
    /// The configuration version that produced these rules.
    pub config_version: u64,
    /// How many messages the session already holds (a count, never content).
    pub history_messages: usize,
    /// How many tool definitions this request advertises (a count).
    pub offered_tools: usize,
}

impl PolicyContext {
    /// Read the decision inputs off `request` and `facts`.
    ///
    /// Copies identifiers, numbers and enum values; it never clones `input`,
    /// `tools` or any message, so the cost does not grow with the request.
    pub fn read(request: &LlmRequest, agent: &str, facts: &RequestFacts) -> Self {
        Self::assemble(
            request.request_id.clone(),
            agent,
            &request.model,
            request.api_mode,
            request.temperature,
            request.reasoning_effort,
            request
                .provider_request
                .as_ref()
                .map(|snapshot| snapshot.tools.len())
                .unwrap_or(0),
            request.intent,
            facts,
        )
    }

    /// Read the decision inputs off the host's assembled typed snapshot.
    ///
    /// The snapshot carries every value the request will send; the correlation
    /// id and the classified intent are not part of it, so the caller supplies
    /// them. Nothing is cloned but the identifiers and counts.
    pub fn from_provider_request(
        request: &react::llm::ProviderRequest,
        agent: &str,
        intent: ActionIntent,
        facts: &RequestFacts,
    ) -> Self {
        Self::assemble(
            None,
            agent,
            &request.model,
            request.api_mode,
            request.temperature,
            request.reasoning_effort,
            request.tools.len(),
            intent,
            facts,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn assemble(
        request_id: Option<String>,
        agent: &str,
        model: &str,
        api_mode: ApiMode,
        temperature: Option<f32>,
        reasoning_effort: Option<ReasoningEffort>,
        offered_tools: usize,
        intent: ActionIntent,
        facts: &RequestFacts,
    ) -> Self {
        let temperature_source = facts.temperature_source.unwrap_or_else(|| {
            if temperature.is_some() {
                ParamSource::HostDefault
            } else {
                ParamSource::ModelDefault
            }
        });
        let reasoning_effort_source = facts.reasoning_effort_source.unwrap_or_else(|| {
            if reasoning_effort.is_some() {
                ParamSource::HostDefault
            } else {
                ParamSource::ModelDefault
            }
        });
        Self {
            request_id,
            agent: agent.to_string(),
            model: model.to_string(),
            api_mode,
            temperature: Reading::new(temperature, temperature_source),
            reasoning_effort: Reading::new(reasoning_effort, reasoning_effort_source),
            allowed: facts.allowed.iter().copied().collect(),
            capabilities: facts
                .capabilities
                .with_sent(temperature.is_some(), reasoning_effort.is_some()),
            intent,
            config_version: facts.config_version,
            history_messages: facts.history_messages,
            offered_tools,
        }
    }

    /// Whether this round may adjust `param`.
    pub fn allows(&self, param: Param) -> bool {
        self.allowed.contains(&param)
    }

    /// Where the value a request carries for `param` came from.
    pub fn source(&self, param: Param) -> ParamSource {
        match param {
            Param::Temperature => self.temperature.source,
            Param::ReasoningEffort => self.reasoning_effort.source,
        }
    }

    /// The parameters a policy round may actually change.
    ///
    /// The host's allowance minus the reader's own choices: a value the reader
    /// set is locked, so advice about it is never even dispatched.
    pub fn open(&self) -> Vec<Param> {
        self.allowed
            .iter()
            .copied()
            .filter(|param| !self.source(*param).is_locked())
            .collect()
    }
}
