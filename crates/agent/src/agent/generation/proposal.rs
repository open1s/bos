//! A single policy's output (issue #466).

use react::llm::ReasoningEffort;

use super::context::Param;

/// The value a suggestion asks for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ProposedValue {
    /// A sampling temperature.
    Temperature(f32),
    /// A reasoning effort.
    ReasoningEffort(ReasoningEffort),
}

impl ProposedValue {
    /// The parameter this value belongs to.
    pub fn param(&self) -> Param {
        match self {
            ProposedValue::Temperature(_) => Param::Temperature,
            ProposedValue::ReasoningEffort(_) => Param::ReasoningEffort,
        }
    }

    /// The value as audit text (`"0.2"`, `"high"`).
    pub fn describe(&self) -> String {
        match self {
            ProposedValue::Temperature(value) => format!("{value}"),
            ProposedValue::ReasoningEffort(effort) => effort.as_str().to_string(),
        }
    }
}

/// One parameter suggestion inside a proposal.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Suggestion {
    /// The parameter being advised on.
    pub param: Param,
    /// The value being advised.
    pub value: ProposedValue,
    /// A short, stable explanation code for the audit (never user text).
    pub explanation: &'static str,
}

impl Suggestion {
    /// A suggestion for `param`, with the explanation code the audit records.
    pub fn new(param: Param, value: ProposedValue, explanation: &'static str) -> Self {
        Self {
            param,
            value,
            explanation,
        }
    }

    /// Whether the value belongs to the parameter it is filed under.
    pub fn is_consistent(&self) -> bool {
        self.value.param() == self.param
    }
}

/// What one policy says about one request.
#[derive(Debug, Clone, PartialEq)]
pub struct PolicyProposal {
    /// The policy's own confidence, when the rule can honestly express one.
    pub confidence: Option<f32>,
    /// The advice itself.
    pub suggestions: Vec<Suggestion>,
    /// A short, stable explanation code for the proposal as a whole.
    pub explanation: &'static str,
}

impl PolicyProposal {
    /// A policy with nothing to say: recorded, and it never clears a value.
    pub fn no_opinion() -> Self {
        Self {
            confidence: None,
            suggestions: Vec::new(),
            explanation: "no-opinion",
        }
    }

    /// A proposal carrying `suggestions`.
    pub fn suggests(explanation: &'static str, suggestions: Vec<Suggestion>) -> Self {
        Self {
            confidence: None,
            suggestions,
            explanation,
        }
    }

    /// Attach the policy's own confidence.
    pub fn with_confidence(mut self, confidence: f32) -> Self {
        self.confidence = Some(confidence);
        self
    }

    /// Whether this proposal asks for anything at all.
    pub fn is_no_opinion(&self) -> bool {
        self.suggestions.is_empty()
    }
}
