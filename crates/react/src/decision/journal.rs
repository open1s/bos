//! Bounded, redacted decision journal with trace correlation and events.

use std::collections::{BTreeSet, VecDeque};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::context::{is_secret_key, redact_value};
use super::types::{
    Correlation, DataClassification, DecisionContractId, DecisionContractVersion,
    DecisionEvaluation, DecisionId, DecisionOutcome, DecisionRecord, DecisionRequestId,
    DecisionType, FallbackAction, PolicyDisposition,
};

/// Default number of records retained.
pub const DEFAULT_JOURNAL_CAPACITY: usize = 512;
/// Default retention window in milliseconds (7 days).
pub const DEFAULT_JOURNAL_MAX_AGE_MS: u64 = 7 * 24 * 60 * 60 * 1_000;

/// Journal constraints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct JournalConfig {
    /// Maximum retained records; the oldest are evicted first.
    pub capacity: usize,
    /// Retention window in milliseconds.
    pub max_age_ms: u64,
    /// Whether redacted input content is recorded at all.
    pub include_inputs: bool,
    /// Maximum characters kept per string value.
    pub max_string_chars: usize,
    /// Registered secret literals scrubbed from values.
    pub secrets: Vec<String>,
}

impl Default for JournalConfig {
    fn default() -> Self {
        Self {
            capacity: DEFAULT_JOURNAL_CAPACITY,
            max_age_ms: DEFAULT_JOURNAL_MAX_AGE_MS,
            include_inputs: false,
            max_string_chars: 256,
            secrets: Vec::new(),
        }
    }
}

/// Access scope for journal queries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct JournalAccess {
    /// Only records in this workspace are visible; `None` is unrestricted.
    pub workspace: Option<String>,
    /// Only records for this principal are visible; `None` is unrestricted.
    pub principal: Option<String>,
    /// Whether restricted classifications may be read.
    pub allow_confidential: bool,
}

impl JournalAccess {
    /// Runtime-internal unrestricted access.
    pub fn all() -> Self {
        Self {
            workspace: None,
            principal: None,
            allow_confidential: true,
        }
    }

    /// Scoped access for one workspace/principal.
    pub fn scoped(workspace: impl Into<String>, principal: Option<String>) -> Self {
        Self {
            workspace: Some(workspace.into()),
            principal,
            allow_confidential: false,
        }
    }

    /// Whether this access may read the record.
    pub fn allows(&self, record: &DecisionRecord) -> bool {
        if let Some(workspace) = &self.workspace
            && record.workspace.as_deref() != Some(workspace.as_str())
        {
            return false;
        }
        if let Some(principal) = &self.principal
            && record.principal.as_deref() != Some(principal.as_str())
        {
            return false;
        }
        self.allow_confidential || record.data_classification < DataClassification::Confidential
    }
}

/// Query filter over journal records.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct JournalQuery {
    /// Trace id.
    pub trace_id: Option<String>,
    /// Task id.
    pub task_id: Option<String>,
    /// Turn id.
    pub turn_id: Option<String>,
    /// Session id.
    pub session_id: Option<String>,
    /// Decision id.
    pub decision_id: Option<DecisionId>,
    /// Contract id.
    pub contract_id: Option<DecisionContractId>,
    /// Maximum records returned, newest first.
    pub limit: Option<usize>,
}

impl JournalQuery {
    /// Match a record against the filter.
    pub fn matches(&self, record: &DecisionRecord) -> bool {
        self.trace_id
            .as_ref()
            .is_none_or(|value| record.correlation.trace_id.as_ref() == Some(value))
            && self
                .task_id
                .as_ref()
                .is_none_or(|value| record.correlation.task_id.as_ref() == Some(value))
            && self
                .turn_id
                .as_ref()
                .is_none_or(|value| record.correlation.turn_id.as_ref() == Some(value))
            && self
                .session_id
                .as_ref()
                .is_none_or(|value| record.correlation.session_id.as_ref() == Some(value))
            && self
                .decision_id
                .as_ref()
                .is_none_or(|value| &record.decision_id == value)
            && self
                .contract_id
                .as_ref()
                .is_none_or(|value| &record.contract.id == value)
    }
}

/// Bounded decision journal.
pub struct DecisionJournal {
    config: JournalConfig,
    records: Mutex<VecDeque<DecisionRecord>>,
}

impl DecisionJournal {
    /// Create a journal with the given constraints.
    pub fn new(config: JournalConfig) -> Self {
        Self {
            config: JournalConfig {
                capacity: config.capacity.max(1),
                ..config
            },
            records: Mutex::new(VecDeque::new()),
        }
    }

    /// Active journal configuration.
    pub fn config(&self) -> &JournalConfig {
        &self.config
    }

    /// Append a record after redaction and retention stamping.
    pub fn record(&self, mut record: DecisionRecord) -> DecisionRecord {
        sanitize_record(&mut record, &self.config);
        record.expires_at_ms = Some(record.created_at_ms.saturating_add(self.config.max_age_ms));
        let mut records = self.records.lock().expect("journal lock");
        records.push_back(record.clone());
        while records.len() > self.config.capacity {
            records.pop_front();
        }
        record
    }

    /// Remove records expired at `now_ms` and return how many were dropped.
    pub fn purge_expired(&self, now_ms: u64) -> usize {
        let mut records = self.records.lock().expect("journal lock");
        let before = records.len();
        records.retain(|record| record.expires_at_ms.is_none_or(|expires| expires > now_ms));
        before - records.len()
    }

    /// Query records, newest first, filtered by access and query.
    pub fn query(&self, access: &JournalAccess, query: &JournalQuery) -> Vec<DecisionRecord> {
        let records = self.records.lock().expect("journal lock");
        let mut matched: Vec<DecisionRecord> = records
            .iter()
            .rev()
            .filter(|record| access.allows(record) && query.matches(record))
            .cloned()
            .collect();
        if let Some(limit) = query.limit {
            matched.truncate(limit);
        }
        matched
    }

    /// Number of retained records.
    pub fn len(&self) -> usize {
        self.records.lock().expect("journal lock").len()
    }

    /// Whether the journal has no records.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// FNV-1a 64-bit digest used for redacted input correlation.
pub fn digest_hex(value: &Value) -> String {
    let text = serde_json::to_string(value).unwrap_or_default();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn truncate_strings(value: &Value, max_chars: usize) -> Value {
    match value {
        Value::String(text) => {
            if text.chars().count() > max_chars {
                Value::String(text.chars().take(max_chars).collect())
            } else {
                value.clone()
            }
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| {
                    if is_secret_key(key) {
                        (key.clone(), Value::String("[REDACTED]".into()))
                    } else {
                        (key.clone(), truncate_strings(value, max_chars))
                    }
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| truncate_strings(item, max_chars))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn sanitize_record(record: &mut DecisionRecord, config: &JournalConfig) {
    if let Some(input) = &record.input_summary {
        let digest = digest_hex(input);
        let summary = if config.include_inputs {
            let redacted = truncate_strings(
                &redact_value(input, &config.secrets),
                config.max_string_chars,
            );
            serde_json::json!({
                "digest": digest,
                "redacted": redacted,
            })
        } else {
            serde_json::json!({ "digest": digest })
        };
        record.input_summary = Some(summary);
    }
    if let Some(result) = &mut record.result {
        let sanitize_text = |text: &str| -> String {
            let redacted = redact_value(&Value::String(text.to_string()), &config.secrets);
            redacted
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(config.max_string_chars)
                .collect()
        };
        match &mut result.output {
            super::types::ProviderOutput::Choice(output) => {
                for item in &mut output.ranked {
                    if let Some(explanation) = &mut item.explanation {
                        *explanation = sanitize_text(explanation);
                    }
                }
            }
            super::types::ProviderOutput::Score(output) => {
                for item in &mut output.scored {
                    if let Some(explanation) = &mut item.explanation {
                        *explanation = sanitize_text(explanation);
                    }
                }
            }
            super::types::ProviderOutput::Binary(_) => {}
        }
        if let Some(reason) = &mut result.abstain_reason {
            *reason = sanitize_text(reason);
        }
    }
}

/// Decision lifecycle events. They never carry prompts, inputs or candidate
/// descriptions, only identifiers, outcomes and reason codes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum DecisionEvent {
    /// Request accepted and orchestration started.
    RequestStarted {
        /// Decision id.
        decision_id: DecisionId,
        /// Request id.
        request_id: DecisionRequestId,
        /// Contract id.
        contract_id: DecisionContractId,
        /// Contract version.
        contract_version: DecisionContractVersion,
        /// Decision type.
        decision_type: DecisionType,
        /// Correlation.
        correlation: Correlation,
    },
    /// Provider returned a raw result.
    ProviderResult {
        /// Decision id.
        decision_id: DecisionId,
        /// Provider id.
        provider_id: String,
        /// Model id.
        model_id: String,
        /// Model version.
        model_version: String,
        /// Protocol version.
        protocol_version: u16,
        /// Whether the provider abstained.
        abstained: bool,
    },
    /// Raw result evaluated.
    Evaluated {
        /// Decision id.
        decision_id: DecisionId,
        /// Evaluation summary.
        evaluation: DecisionEvaluation,
    },
    /// Fallback resolved for a non-recommended outcome.
    Fallback {
        /// Decision id.
        decision_id: DecisionId,
        /// Fallback action.
        action: FallbackAction,
    },
    /// Record journaled.
    OutcomeRecorded {
        /// Decision id.
        decision_id: DecisionId,
        /// Final outcome.
        outcome: DecisionOutcome,
        /// Caller disposition.
        disposition: PolicyDisposition,
        /// Correlation.
        correlation: Correlation,
    },
}

/// Sink for decision events; hosts bridge this to their audit/bus pipeline.
pub trait DecisionEventSink: Send + Sync {
    /// Emit one event.
    fn emit(&self, event: &DecisionEvent);
}

/// Sink that keeps events in memory for inspection and tests.
#[derive(Default)]
pub struct MemoryEventSink {
    events: Mutex<Vec<DecisionEvent>>,
}

impl MemoryEventSink {
    /// Fresh sink.
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot of emitted events.
    pub fn events(&self) -> Vec<DecisionEvent> {
        self.events.lock().expect("events lock").clone()
    }
}

impl DecisionEventSink for MemoryEventSink {
    fn emit(&self, event: &DecisionEvent) {
        self.events.lock().expect("events lock").push(event.clone());
    }
}

/// Sink that logs a compact, non-sensitive summary through `log`.
pub struct LogEventSink;

impl DecisionEventSink for LogEventSink {
    fn emit(&self, event: &DecisionEvent) {
        match event {
            DecisionEvent::RequestStarted {
                decision_id,
                contract_id,
                contract_version,
                ..
            } => log::debug!(
                "[decision] {decision_id} started contract={contract_id} v{contract_version}"
            ),
            DecisionEvent::ProviderResult {
                decision_id,
                provider_id,
                model_id,
                abstained,
                ..
            } => log::debug!(
                "[decision] {decision_id} provider={provider_id} model={model_id} abstained={abstained}"
            ),
            DecisionEvent::Evaluated {
                decision_id,
                evaluation,
            } => log::debug!(
                "[decision] {decision_id} evaluated outcome={} valid={}",
                evaluation.outcome,
                evaluation.schema_valid
            ),
            DecisionEvent::Fallback {
                decision_id,
                action,
            } => log::debug!("[decision] {decision_id} fallback={action:?}"),
            DecisionEvent::OutcomeRecorded {
                decision_id,
                outcome,
                disposition,
                ..
            } => log::debug!(
                "[decision] {decision_id} recorded outcome={outcome} disposition={disposition:?}"
            ),
        }
    }
}

/// Collect the session/turn/trace keys referenced by a record.
pub fn correlation_keys(record: &DecisionRecord) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    if let Some(value) = &record.correlation.trace_id {
        keys.insert(format!("trace:{value}"));
    }
    if let Some(value) = &record.correlation.task_id {
        keys.insert(format!("task:{value}"));
    }
    if let Some(value) = &record.correlation.session_id {
        keys.insert(format!("session:{value}"));
    }
    keys
}
