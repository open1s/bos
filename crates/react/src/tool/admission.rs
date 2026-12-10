//! Admission control for the tool definitions a request advertises.
//!
//! A request's tool array is part of every step's prompt prefix, so its size is
//! paid again on every model call. A host can mark a definition deferred (see
//! [`crate::tool::registry::Tool::deferred`]) and let `find_tool` reveal it on
//! demand, but NOTHING bounded the definitions that stay in the array: a wide
//! registry - an extension platform, a preset with every bundle on, a machine
//! with a dozen local tools - made each request carry all of them.
//!
//! This module is the missing bound. It is a pure function of the definitions,
//! the policy and the names that must never be withheld, so the request's array
//! and `find_tool`'s catalogue can be derived from the same decision instead of
//! from two guesses at it.
//!
//! Two rules keep the bound safe:
//!
//! - A required definition is never withheld, whatever it costs. The standing
//!   prompt may name it, and a safety tool that silently disappears is worse
//!   than a larger request.
//! - Nothing is dropped silently. Every withheld definition is reported with
//!   its size and the reason, and the caller adds the discovery search in its
//!   place, so the model always has a way back to what was withheld.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use crate::llm::{ActionIntent, LlmMessage, LlmTool, LlmToolKind};

/// User turns a called definition may sit idle before it leaves a pressured
/// request (issue #465).
///
/// The number is the working-set horizon, not a cost knob: eight user turns is
/// longer than a conversation usually spends inside one task, so a definition
/// that crossed it has genuinely left the working set, while a tool the
/// conversation still uses is called again well inside it and never ages.
pub const AGED_TOOL_IDLE_TURNS: usize = 8;

/// Time a definition discovery added to a request may sit uncalled before it
/// leaves again (issue #465).
///
/// This is the second half of the ageing rule, and it exists because a
/// discovery has no call of its own to count from: the model searched for a
/// tool, was handed its schema, and then went elsewhere. [`aged_by_idleness`]
/// can never age such a name - it has no recorded call - so the definition rode
/// every later step of the turn for nothing.
///
/// Discovery is the only place this applies. A tool the request advertised from
/// the start (`read_file`, `bash`, the rest of the base array) keeps the older
/// rule - no call, no ageing - because the model was given it without asking
/// and may reach for it at any point. A tool the model ASKED for is different:
/// the search that produced it is on the record, so a schema it then ignored
/// for five minutes of a long turn is a schema it is not using. Recovery costs
/// one `find_tool` call, which reveals the definition - and its bytes - again.
pub const AGED_DISCOVERY_IDLE: Duration = Duration::from_secs(300);

/// Bytes the initial advertisement leaves for a later `find_tool` reveal.
///
/// The initial array and the discovered definitions spend one per-turn budget;
/// holding a slice back is what makes discovery usable instead of a way back
/// that is always refused. Eight kilobytes is two full-size discovery results,
/// which is more than one turn normally asks for.
pub const DEFAULT_DISCOVERY_RESERVE: usize = 8 * 1024;

/// Why a definition was withheld from the initial request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WithheldReason {
    /// One definition alone is over the per-definition ceiling.
    TooLarge,
    /// The cumulative initial budget has no room left.
    OverBudget,
    /// The tool is outside this turn's initial scope. It stays registered and
    /// callable, and `find_tool` reports it on demand (issue #435).
    IntentScope,
    /// The conversation called the tool once and has not called it for many
    /// turns, so its definition left the request while the request was already
    /// over its send-side ceiling. The tool stays registered, stays callable by
    /// name, and `find_tool` still reports it; calling it again, or a turn whose
    /// request is back under the ceiling, puts the definition back (issue #465).
    ///
    /// A definition discovery added and then left uncalled ages by the other
    /// clock (see [`AGED_DISCOVERY_IDLE`]); either way the way back is the same
    /// `find_tool` call.
    Aged,
}

/// One definition the initial request does not carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithheldTool {
    /// Registered tool name.
    pub name: String,
    /// Serialized definition bytes it would have spent.
    pub bytes: usize,
    /// Why it is not in the array.
    pub reason: WithheldReason,
}

/// The bound applied to one initial tool array.
#[derive(Debug, Clone)]
pub struct AdmissionPolicy {
    /// Per-turn cumulative byte ceiling. Zero admits every definition and
    /// keeps the historical behaviour.
    pub budget: usize,
    /// Ceiling for one optional definition. Zero disables the per-tool check.
    /// A required definition is never refused by it.
    pub per_tool: usize,
    /// Names that must never be withheld.
    pub required: BTreeSet<String>,
    /// Bytes held back from this advertisement for discovery.
    pub reserve: usize,
}

impl AdmissionPolicy {
    /// A policy under `budget` bytes with the default discovery reserve.
    pub fn new(budget: usize, per_tool: usize) -> Self {
        Self {
            budget,
            per_tool,
            required: BTreeSet::new(),
            reserve: DEFAULT_DISCOVERY_RESERVE,
        }
    }

    /// Never withhold `name`.
    pub fn require(mut self, name: impl Into<String>) -> Self {
        self.required.insert(name.into());
        self
    }

    /// Hold back bytes for discovery, capped at the budget itself.
    pub fn with_reserve(mut self, bytes: usize) -> Self {
        self.reserve = bytes;
        self
    }

    /// Bytes the initial advertisement may spend; zero when the budget is off.
    pub fn initial_limit(&self) -> usize {
        if self.budget == 0 {
            0
        } else {
            self.budget.saturating_sub(self.reserve)
        }
    }
}

impl Default for AdmissionPolicy {
    fn default() -> Self {
        Self::new(0, 0)
    }
}

/// Which definitions a host considers core to a work turn.
///
/// The initial array is scoped by intent (issue #435): a conversation carries
/// only the discovery surface, a work turn carries the host's core workspace
/// tools, and every specialist stays one `find_tool` call away. The core set is
/// declared by the host because only it knows which of its tools are the
/// workspace primitives; the byte budget from issue #292 then applies to the
/// smaller array.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InitialToolScope {
    /// Names admitted initially for a work turn.
    pub core: BTreeSet<String>,
    /// Prefixes admitted initially for a work turn, e.g. `job_`.
    pub core_prefixes: Vec<String>,
}

impl InitialToolScope {
    /// Build a scope from exact names and name prefixes.
    pub fn new(
        names: impl IntoIterator<Item = impl Into<String>>,
        prefixes: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            core: names.into_iter().map(Into::into).collect(),
            core_prefixes: prefixes.into_iter().map(Into::into).collect(),
        }
    }

    /// Whether a definition is part of the work-turn core.
    pub fn admits(&self, name: &str) -> bool {
        self.core.contains(name)
            || self
                .core_prefixes
                .iter()
                .any(|prefix| name.starts_with(prefix.as_str()))
    }
}

/// Split the candidate definitions by the turn's intent.
///
/// - `Action`: the host's core scope (and every provider-owned definition).
/// - `Explanation` / `Unknown`: no execution tools; discovery is the only
///   surface. The caller adds `find_tool`, so every withheld definition stays
///   reachable.
///
/// A provider-owned tool (a hosted `web_search` / `file_search` /
/// `computer_use`) is always kept: it is not in the local registry, so the
/// discovery search could not restore it. Withholding one would silently remove
/// a capability the provider itself runs.
///
/// The output keeps the input order; admission sorts the array afterwards, so
/// the request prefix remains a function of the set.
pub fn split_for_intent(
    intent: ActionIntent,
    tools: Vec<LlmTool>,
    scope: &InitialToolScope,
) -> (Vec<LlmTool>, Vec<WithheldTool>) {
    let work = intent == ActionIntent::Action;
    let mut kept: Vec<LlmTool> = Vec::with_capacity(tools.len());
    let mut withheld: Vec<WithheldTool> = Vec::new();
    for tool in tools {
        if tool.kind != LlmToolKind::Function || (work && scope.admits(&tool.name)) {
            kept.push(tool);
        } else {
            withheld.push(WithheldTool {
                name: tool.name.clone(),
                bytes: tool.schema_bytes(),
                reason: WithheldReason::IntentScope,
            });
        }
    }
    (kept, withheld)
}

/// The tool whose result hands a definition to the model.
///
/// Everything ageing may withhold arrived through this search; the name is the
/// contract between the two crates that agree on it.
pub const DISCOVERY_TOOL: &str = "find_tool";

/// The names the conversation was handed by a `find_tool` result.
///
/// This is the ageing rule's subject set (issue #465). Ageing is a decision
/// about definitions the conversation ASKED for and then stopped using: the
/// model searched, was handed a schema, called it, and moved on. A definition
/// the request advertised from the start - `read_file`, `bash`, the host's core
/// surface - is not a discovery, and withholding it would be a change to what
/// the agent offers rather than housekeeping of what it accumulated.
///
/// The search's result arrives in the same envelope every tool result uses, so
/// the definitions are read out of its `data`: a `tools` array of described
/// definitions, or a single top-level definition for an exact-name lookup. Both
/// shapes are exactly the ones the engine's reveal accepts, so this set is the
/// same set the request actually gained.
pub fn discovered_tool_names(messages: &[LlmMessage]) -> BTreeSet<String> {
    let mut searches: BTreeSet<&str> = BTreeSet::new();
    for message in messages {
        if let LlmMessage::AssistantToolCall {
            tool_call_id, name, ..
        } = message
            && name == DISCOVERY_TOOL
        {
            searches.insert(tool_call_id.as_str());
        }
    }
    let mut names = BTreeSet::new();
    if searches.is_empty() {
        return names;
    }
    for message in messages {
        let LlmMessage::ToolResult {
            tool_call_id,
            content,
        } = message
        else {
            continue;
        };
        if !searches.contains(tool_call_id.as_str()) {
            continue;
        }
        let Ok(envelope) = serde_json::from_str::<serde_json::Value>(content) else {
            continue;
        };
        let data = envelope.get("data").unwrap_or(&envelope);
        if let Some(tools) = data.get("tools").and_then(serde_json::Value::as_array) {
            for tool in tools {
                if let Some(name) = tool.get("name").and_then(serde_json::Value::as_str) {
                    names.insert(name.to_string());
                }
            }
        }
        if data.get("parameters").is_some()
            && let Some(name) = data.get("name").and_then(serde_json::Value::as_str)
        {
            names.insert(name.to_string());
        }
    }
    names
}

/// The discovered definitions the conversation stopped using, by idle turns.
///
/// A definition the model was handed by `find_tool`, called once and then left
/// alone for many turns still rides every request afterwards, spending its bytes
/// on every step of a conversation that has moved on (issue #465). This returns
/// those names so the caller can withhold them while the request is over its
/// ceiling.
///
/// Three properties keep it from costing a capability the model needs:
///
/// - Only a DISCOVERED name can age (see [`discovered_tool_names`]). A core tool
///   the host advertises from the start never leaves the array, however long it
///   goes uncalled: the model was given it without asking, so its idleness is
///   not evidence that the working set moved on.
/// - Only a name with a recorded call can age. A tool the conversation never
///   used is a tool it may use next, so it stays. A discovery handed over and
///   left uncalled has its own clock: [`AGED_DISCOVERY_IDLE`] (see
///   [`aged_uncalled_discoveries`]).
/// - Idleness is counted in user turns - the conversation's own clock - not in
///   messages: a burst of tool results inside one turn leaves every definition
///   of that turn in place.
///
/// The result is name-sorted, so the caller's withholds and the request's array
/// stay a function of the set.
pub fn aged_by_idleness(messages: &[LlmMessage], idle_turns: usize) -> BTreeSet<String> {
    // Index of the newest call per name; a name absent here was never called.
    let mut last_call: BTreeMap<&str, usize> = BTreeMap::new();
    let mut user_turns: Vec<usize> = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        match message {
            LlmMessage::AssistantToolCall { name, .. } => {
                last_call.insert(name.as_str(), index);
            }
            LlmMessage::User { .. } => user_turns.push(index),
            _ => {}
        }
    }
    let discovered = discovered_tool_names(messages);
    let mut aged = BTreeSet::new();
    for (name, call) in last_call {
        if !discovered.contains(name) {
            continue;
        }
        let idle = user_turns.len() - user_turns.partition_point(|turn| *turn <= call);
        if idle >= idle_turns {
            aged.insert(name.to_string());
        }
    }
    aged
}

/// One definition discovery put into a request, as the ageing rule sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovery {
    /// Registered tool name.
    pub name: String,
    /// When the definition joined the request.
    pub revealed_at: Instant,
    /// Whether the model has called the tool since.
    pub called: bool,
}

/// The discoveries that have sat in the request uncalled for `idle`.
///
/// [`aged_by_idleness`] ages a name by the distance from its last CALL, so a
/// discovery the model never called cannot age there at all. This is the clock
/// that case needs: the reveal itself is the record, so a definition the model
/// asked for and then left alone for [`AGED_DISCOVERY_IDLE`] leaves the request
/// instead of riding every step of a long turn.
///
/// Two properties keep it safe:
///
/// - Only a discovery is eligible. A definition the request advertised from the
///   start has no reveal on the record and never appears here, so a base tool
///   the model has not needed yet (`read_file`) is never aged by time.
/// - A single successful call settles it. The model used the definition, so it
///   stays for the rest of the turn whatever the clock says.
///
/// The result is name-sorted, so the caller's removal and the request's array
/// stay a function of the set.
pub fn aged_uncalled_discoveries(
    discoveries: &[Discovery],
    now: Instant,
    idle: Duration,
) -> Vec<String> {
    let mut aged: Vec<String> = discoveries
        .iter()
        .filter(|discovery| {
            !discovery.called && now.saturating_duration_since(discovery.revealed_at) >= idle
        })
        .map(|discovery| discovery.name.clone())
        .collect();
    aged.sort();
    aged
}

/// What one admission did to the array.
#[derive(Debug, Clone, Default)]
pub struct Admission {
    /// The definitions the request carries, name-sorted. Required definitions
    /// keep their place even when the budget is overdrawn.
    pub tools: Vec<LlmTool>,
    /// Definition bytes the admitted array spends.
    pub bytes: usize,
    /// Bytes the required definitions alone spend.
    pub required_bytes: usize,
    /// Definitions the initial request does not carry, name-sorted.
    pub withheld: Vec<WithheldTool>,
    /// The initial ceiling that was applied; zero when the budget is off.
    pub limit: usize,
    /// Whether the required definitions alone exceed `limit`. The array still
    /// carries them; optional definitions are all withheld.
    pub over_budget: bool,
}

impl Admission {
    /// Whether anything left the initial request.
    pub fn has_withheld(&self) -> bool {
        !self.withheld.is_empty()
    }

    /// The withheld names, sorted.
    pub fn withheld_names(&self) -> Vec<String> {
        self.withheld.iter().map(|tool| tool.name.clone()).collect()
    }

    /// The withheld names as a set, for a catalogue or a telemetry sink.
    pub fn withheld_set(&self) -> BTreeSet<String> {
        self.withheld.iter().map(|tool| tool.name.clone()).collect()
    }

    /// The total bytes of every definition the array left out.
    pub fn withheld_bytes(&self) -> usize {
        self.withheld.iter().map(|tool| tool.bytes).sum()
    }
}

/// Admit the definitions a request may carry.
///
/// The result is deterministic: candidates are visited in name order, so the
/// same registry always yields the same array and the provider's cached prefix
/// cannot reshuffle because a tool was registered in a different order.
///
/// A definition that does not fit is skipped, and the scan continues: a single
/// oversized specialist does not cost every smaller definition behind it.
pub fn admit(tools: Vec<LlmTool>, policy: &AdmissionPolicy) -> Admission {
    let mut candidates = tools;
    candidates.sort_by(|a, b| a.name.cmp(&b.name));
    candidates.dedup_by(|a, b| a.name == b.name);

    if policy.budget == 0 {
        let bytes = candidates.iter().map(LlmTool::schema_bytes).sum();
        return Admission {
            tools: candidates,
            bytes,
            required_bytes: bytes,
            withheld: Vec::new(),
            limit: 0,
            over_budget: false,
        };
    }

    let limit = policy.initial_limit();
    let mut admitted: Vec<LlmTool> = Vec::with_capacity(candidates.len());
    let mut withheld: Vec<WithheldTool> = Vec::new();
    let mut bytes = 0usize;
    let mut required_bytes = 0usize;

    // Required definitions are priced first: the budget cannot buy an optional
    // definition with room a required one needs.
    for tool in candidates
        .iter()
        .filter(|tool| policy.required.contains(&tool.name))
    {
        let size = tool.schema_bytes();
        required_bytes = required_bytes.saturating_add(size);
        bytes = bytes.saturating_add(size);
        admitted.push(tool.clone());
    }

    for tool in candidates
        .iter()
        .filter(|tool| !policy.required.contains(&tool.name))
    {
        let size = tool.schema_bytes();
        if policy.per_tool != 0 && size > policy.per_tool {
            withheld.push(WithheldTool {
                name: tool.name.clone(),
                bytes: size,
                reason: WithheldReason::TooLarge,
            });
            continue;
        }
        if bytes.saturating_add(size) > limit {
            withheld.push(WithheldTool {
                name: tool.name.clone(),
                bytes: size,
                reason: WithheldReason::OverBudget,
            });
            continue;
        }
        bytes = bytes.saturating_add(size);
        admitted.push(tool.clone());
    }

    // The array is the provider's cached prefix, so its order is the set's,
    // not the order the required pass happened to visit.
    admitted.sort_by(|a, b| a.name.cmp(&b.name));
    Admission {
        tools: admitted,
        bytes,
        required_bytes,
        withheld,
        limit,
        over_budget: required_bytes > limit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, schema_bytes: usize) -> LlmTool {
        // A description of the requested size keeps each case readable; the
        // definition's price is the sum of its parts (see LlmTool::schema_bytes).
        LlmTool::function(
            name,
            "d".repeat(schema_bytes),
            serde_json::json!({"type": "object"}),
        )
    }

    #[test]
    fn a_registry_larger_than_the_budget_is_bounded() {
        let tools: Vec<LlmTool> = (0..100)
            .map(|index| tool(&format!("tool_{index:03}"), 1_000))
            .collect();
        let policy = AdmissionPolicy::new(10_000, 1_000_000).with_reserve(0);
        let admission = admit(tools.clone(), &policy);

        assert!(
            admission.bytes <= admission.limit,
            "admitted {} bytes over a {} byte limit",
            admission.bytes,
            admission.limit
        );
        assert!(
            !admission.withheld.is_empty(),
            "the rest is reported, not dropped"
        );
        assert_eq!(
            admission.withheld_bytes(),
            tools.iter().map(LlmTool::schema_bytes).sum::<usize>() - admission.bytes,
            "every withheld byte is accounted"
        );
        assert_eq!(
            admission.tools.len() + admission.withheld.len(),
            tools.len(),
            "every definition is either admitted or reported"
        );
        assert!(admission.bytes > 0, "the budget admits what fits");
    }

    #[test]
    fn a_required_definition_is_never_withheld() {
        let tools = vec![
            tool("bash", 4_000),
            tool("optional_small", 1_000),
            tool("optional_big", 9_000),
        ];
        let policy = AdmissionPolicy::new(6_000, 2_000)
            .with_reserve(0)
            .require("bash");
        let admission = admit(tools, &policy);

        let names: Vec<&str> = admission.tools.iter().map(|t| t.name.as_str()).collect();
        assert!(
            names.contains(&"bash"),
            "the required tool stays: {names:?}"
        );
        assert!(
            !names.contains(&"optional_big"),
            "an optional tool over the per-tool ceiling leaves: {names:?}"
        );
        assert_eq!(admission.withheld_names(), vec!["optional_big".to_string()]);
        assert!(
            admission.required_bytes >= 4_000,
            "the required definition's own bytes are counted"
        );
        assert!(!admission.over_budget);
    }

    #[test]
    fn required_definitions_over_the_budget_are_still_sent_and_reported() {
        let tools = vec![
            tool("must_a", 4_000),
            tool("must_b", 4_000),
            tool("extra", 500),
        ];
        let policy = AdmissionPolicy::new(5_000, 10_000)
            .with_reserve(0)
            .require("must_a")
            .require("must_b");
        let admission = admit(tools, &policy);

        assert_eq!(admission.tools.len(), 2, "both required definitions stay");
        assert!(admission.over_budget, "the overdraft is reported");
        assert_eq!(admission.withheld_names(), vec!["extra".to_string()]);
    }

    #[test]
    fn a_smaller_definition_behind_an_oversized_one_is_admitted() {
        let tools = vec![
            tool("a_huge", 50_000),
            tool("b_small", 1_000),
            tool("c_small", 1_000),
        ];
        let policy = AdmissionPolicy::new(10_000, 1_000_000).with_reserve(0);
        let admission = admit(tools, &policy);

        let names: Vec<&str> = admission.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["b_small", "c_small"]);
        assert_eq!(
            admission.withheld_names(),
            vec!["a_huge".to_string()],
            "the scan does not stop at the first definition that does not fit"
        );
    }

    #[test]
    fn the_reserve_is_held_back_for_discovery() {
        let policy = AdmissionPolicy::new(64 * 1024, 16 * 1024);
        assert_eq!(
            policy.initial_limit(),
            64 * 1024 - DEFAULT_DISCOVERY_RESERVE
        );
        assert_eq!(
            AdmissionPolicy::new(4 * 1024, 0).initial_limit(),
            0,
            "a reserve larger than the budget leaves nothing, not a negative limit"
        );
    }

    #[test]
    fn zero_budget_admits_everything() {
        let tools = vec![tool("a", 50_000), tool("b", 50_000)];
        let admission = admit(tools, &AdmissionPolicy::default());
        assert_eq!(admission.tools.len(), 2);
        assert!(!admission.has_withheld());
        assert_eq!(admission.limit, 0, "zero means the budget is off");
    }

    #[test]
    fn the_array_is_name_sorted_whatever_the_registration_order() {
        let forward = vec![tool("alpha", 100), tool("mike", 100), tool("zulu", 100)];
        let mut reverse = forward.clone();
        reverse.reverse();
        let policy = AdmissionPolicy::new(10_000, 10_000);

        assert_eq!(
            admit(forward, &policy)
                .tools
                .iter()
                .map(|t| t.name.clone())
                .collect::<Vec<_>>(),
            admit(reverse, &policy)
                .tools
                .iter()
                .map(|t| t.name.clone())
                .collect::<Vec<_>>(),
            "the cached prefix cannot depend on registration order"
        );
    }

    #[test]
    fn a_conversation_keeps_no_execution_tools_and_work_keeps_the_core() {
        let tools = vec![
            tool("read_file", 100),
            tool("bash", 100),
            tool("federation_search", 100),
            LlmTool::web_search(None),
        ];
        let scope = InitialToolScope::new(["read_file", "bash"], ["job_"]);

        let (kept, withheld) = split_for_intent(ActionIntent::Unknown, tools.clone(), &scope);
        let kept_names: Vec<&str> = kept.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(
            kept_names,
            vec!["web_search"],
            "conversation keeps only provider-owned definitions"
        );
        assert_eq!(
            withheld
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            vec!["read_file", "bash", "federation_search"]
        );
        assert!(
            withheld
                .iter()
                .all(|tool| tool.reason == WithheldReason::IntentScope)
        );

        let (kept, withheld) = split_for_intent(ActionIntent::Action, tools, &scope);
        let kept_names: Vec<&str> = kept.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(
            kept_names,
            vec!["read_file", "bash", "web_search"],
            "work keeps the core plus provider-owned definitions"
        );
        assert_eq!(
            withheld
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            vec!["federation_search"],
            "a specialist stays discoverable"
        );
    }

    #[test]
    fn the_core_scope_accepts_name_prefixes() {
        let scope = InitialToolScope::new(["bash"], ["job_"]);
        assert!(scope.admits("bash"));
        assert!(scope.admits("job_output"));
        assert!(!scope.admits("schedule_create"));
    }

    #[test]
    fn a_repeat_of_one_name_is_admitted_once() {
        let tools = vec![tool("echo", 100), tool("echo", 200), tool("zulu", 100)];
        let admission = admit(tools, &AdmissionPolicy::new(10_000, 10_000));
        assert_eq!(
            admission.tools.iter().filter(|t| t.name == "echo").count(),
            1
        );
    }

    // ---------------------------------------------------------------------
    // Idleness ageing (issue #465)
    // ---------------------------------------------------------------------

    fn user(text: &str) -> LlmMessage {
        LlmMessage::User {
            content: crate::llm::Content::text(text),
        }
    }

    fn call(id: &str, name: &str) -> LlmMessage {
        LlmMessage::AssistantToolCall {
            tool_call_id: id.to_string(),
            name: name.to_string(),
            args: serde_json::json!({}),
        }
    }

    fn result(id: &str) -> LlmMessage {
        LlmMessage::ToolResult {
            tool_call_id: id.to_string(),
            content: "ok".to_string(),
        }
    }

    /// One user turn that calls `name`, then answers.
    fn turn(index: usize, name: &str) -> Vec<LlmMessage> {
        vec![
            user(&format!("turn {index}")),
            call(&format!("call-{index}"), name),
            result(&format!("call-{index}")),
        ]
    }

    fn history(names: &[&str]) -> Vec<LlmMessage> {
        names
            .iter()
            .enumerate()
            .flat_map(|(index, name)| turn(index, name))
            .collect()
    }

    /// One `find_tool` step that hands `name` over, in the shape the search
    /// reports an exact-name lookup.
    fn searched(index: usize, name: &str) -> Vec<LlmMessage> {
        vec![
            user(&format!("find {index}")),
            call(&format!("search-{index}"), DISCOVERY_TOOL),
            LlmMessage::ToolResult {
                tool_call_id: format!("search-{index}"),
                content: serde_json::json!({
                    "status": "success",
                    "data": {
                        "name": name,
                        "description": "a tool",
                        "parameters": {"type": "object"},
                    },
                })
                .to_string(),
            },
        ]
    }

    /// A discovery the conversation called and then left behind is the one that
    /// ages; one it keeps using stays.
    #[test]
    fn only_the_idle_discovery_ages() {
        let mut messages = searched(90, "idle");
        messages.extend(turn(91, "idle"));
        messages.extend(searched(92, "busy"));
        for index in 0..=AGED_TOOL_IDLE_TURNS {
            messages.extend(turn(index, "busy"));
        }

        let aged = aged_by_idleness(&messages, AGED_TOOL_IDLE_TURNS);
        assert_eq!(
            aged.into_iter().collect::<Vec<_>>(),
            vec!["idle".to_string()],
            "the discovered tool the conversation stopped using is the only one aged"
        );
    }

    /// A core definition the host advertises from the start never ages, however
    /// long it is idle: it was not discovered, so its idleness says nothing
    /// about the working set.
    #[test]
    fn a_core_definition_never_ages() {
        let mut messages = turn(0, "read_file");
        messages.extend(history(&["bash"; AGED_TOOL_IDLE_TURNS + 4]));

        assert!(
            aged_by_idleness(&messages, AGED_TOOL_IDLE_TURNS).is_empty(),
            "ageing is scoped to what find_tool handed over"
        );
    }

    /// The search is what marks a name eligible, so a name no result carried is
    /// not aged even when it was called and then abandoned.
    #[test]
    fn a_search_that_named_another_tool_does_not_make_a_name_eligible() {
        let mut messages = searched(0, "handed_over");
        messages.extend(turn(1, "never_handed_over"));
        messages.extend(history(&["bash"; AGED_TOOL_IDLE_TURNS + 2]));

        let aged = aged_by_idleness(&messages, AGED_TOOL_IDLE_TURNS);
        assert!(
            !aged.contains("never_handed_over"),
            "only the names the result carried are eligible: {aged:?}"
        );
    }

    /// A discovered tool the conversation never used is one it may use next.
    #[test]
    fn a_definition_never_called_never_ages() {
        let mut messages = searched(90, "wanted");
        messages.extend(history(&["busy"; AGED_TOOL_IDLE_TURNS + 4]));
        assert!(
            aged_by_idleness(&messages, AGED_TOOL_IDLE_TURNS).is_empty(),
            "idleness is measured from a call, so an unused tool cannot be idle"
        );
    }

    /// The clock is user turns, not messages: a tool loop's burst of calls and
    /// results inside one turn leaves that turn's definitions alone.
    #[test]
    fn a_burst_inside_one_turn_does_not_age() {
        let mut messages = searched(90, "read_file");
        messages.extend([user("go"), call("a", "read_file")]);
        for index in 0..40 {
            messages.push(result(&format!("a{index}")));
            messages.push(call(&format!("a{index}"), "read_file"));
        }
        messages.push(result("last"));
        assert!(
            aged_by_idleness(&messages, AGED_TOOL_IDLE_TURNS).is_empty(),
            "forty results in one turn is not idleness"
        );
    }

    /// A tool used again inside the horizon is back in the working set: the
    /// newest call resets the clock, which is what makes a `find_tool` reveal
    /// followed by a call restore the definition.
    #[test]
    fn the_newest_call_resets_the_clock() {
        let mut messages = searched(90, "idle_then_used");
        let mut names: Vec<&str> = vec!["idle_then_used"];
        names.extend(std::iter::repeat_n("other", AGED_TOOL_IDLE_TURNS - 1));
        names.push("idle_then_used");
        messages.extend(history(&names));
        assert!(
            !aged_by_idleness(&messages, AGED_TOOL_IDLE_TURNS).contains("idle_then_used"),
            "a call inside the horizon keeps the definition"
        );
    }

    // ---------------------------------------------------------------------
    // Discovery ageing (issue #465): the clock for a definition that was
    // handed over and never called.
    // ---------------------------------------------------------------------

    /// A definition a search handed over now. The caller states elapsed time by
    /// the `now` it inspects it at, so no case sleeps and no clock is mocked.
    fn discovery(name: &str, called: bool) -> Discovery {
        Discovery {
            name: name.to_string(),
            revealed_at: Instant::now(),
            called,
        }
    }

    /// The case the turn-based rule cannot see: a schema the model asked for,
    /// was given, and then never called.
    #[test]
    fn a_discovery_left_uncalled_past_the_horizon_ages() {
        let discoveries = vec![discovery("deploy", false)];
        assert_eq!(
            aged_uncalled_discoveries(
                &discoveries,
                Instant::now() + AGED_DISCOVERY_IDLE,
                AGED_DISCOVERY_IDLE
            ),
            vec!["deploy".to_string()],
            "a schema the model asked for and ignored leaves the request"
        );
    }

    /// Two exemptions: a definition the model used, and one that has not been
    /// idle long enough.
    #[test]
    fn a_called_or_fresh_discovery_stays() {
        let used = vec![discovery("used", true)];
        let fresh = vec![discovery("fresh", false)];
        let long = Instant::now() + AGED_DISCOVERY_IDLE * 4;
        assert!(
            aged_uncalled_discoveries(&used, long, AGED_DISCOVERY_IDLE).is_empty(),
            "one call settles a discovery, however long it then sits"
        );
        assert!(
            aged_uncalled_discoveries(
                &fresh,
                Instant::now() + AGED_DISCOVERY_IDLE / 4,
                AGED_DISCOVERY_IDLE
            )
            .is_empty(),
            "a young discovery has not had its chance yet"
        );
    }

    /// Several discoveries age in one pass, name-sorted so the request's array
    /// stays a function of the set.
    #[test]
    fn several_discoveries_age_in_name_order() {
        let discoveries = vec![
            discovery("zulu", false),
            discovery("alpha", false),
            discovery("kept", true),
        ];
        assert_eq!(
            aged_uncalled_discoveries(
                &discoveries,
                Instant::now() + AGED_DISCOVERY_IDLE,
                AGED_DISCOVERY_IDLE
            ),
            vec!["alpha".to_string(), "zulu".to_string()]
        );
    }
}
