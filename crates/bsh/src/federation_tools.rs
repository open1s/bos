//! Model-facing tools for the federation node.

use std::collections::VecDeque;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use agent::capability::{
    CapabilityId, InvocationContext, InvocationId, NodeId, Principal, WorkspaceId, unix_ms,
};
use agent::tools::{Tool, ToolError};
use federation::{
    ArtifactCleanupRequest, ArtifactRef, DelegationId, DelegationRequest, KnowledgePurpose,
    KnowledgeQuery,
};
use serde_json::{Value, json};

/// One federation tool, selected by name.
pub(crate) struct FederationTool {
    name: &'static str,
    decision: Option<std::sync::Arc<react::decision::DecisionRuntime>>,
}

impl FederationTool {
    /// The full bundle, in the order the model sees it.
    #[cfg(test)]
    pub(crate) fn bundle() -> Vec<Self> {
        Self::bundle_with_decision(None)
    }

    pub(crate) fn bundle_with_decision(
        decision: Option<std::sync::Arc<react::decision::DecisionRuntime>>,
    ) -> Vec<Self> {
        [
            "status",
            "peers",
            "capabilities",
            "delegate",
            "await",
            "cancel",
            "query",
            "cleanup",
        ]
        .into_iter()
        .map(|name| Self {
            decision: decision.clone(),
            name: match name {
                "status" => "poll_federation_status",
                "peers" => "list_federation_peers",
                "capabilities" => "list_federation_capabilities",
                "delegate" => "spawn_federation_delegation",
                "await" => "poll_federation_delegation",
                "cancel" => "kill_federation_delegation",
                "query" => "poll_federation_peer_knowledge",
                "cleanup" => "kill_federation_peer_artifacts",
                _ => unreachable!("a fixed tool list"),
            },
        })
        .collect()
    }
}

fn runtime() -> Result<std::sync::Arc<crate::federation_node::FederationRuntime>, ToolError> {
    crate::federation_node::running()
        .ok_or_else(|| ToolError::Failed("the federation node is not running".to_string()))
}

fn context() -> InvocationContext {
    let mut context = InvocationContext::local(
        InvocationId::new(agent_request_id("agent-fed")),
        Principal::Local {
            session: "agent".to_string(),
            preset: "federation".to_string(),
        },
        WorkspaceId::new("ws:federation").expect("a workspace"),
    );
    context.deadline = Some(Instant::now() + Duration::from_secs(30));
    context
}

/// Send a delegation and return its record.
pub(crate) async fn delegate_record(
    target: &str,
    objective: &str,
    capability: Option<&str>,
    input: Value,
) -> Result<federation::DelegationRecord, ToolError> {
    delegate_record_until(target, objective, capability, input, unix_ms() + 30_000).await
}

/// The same submission with an explicit execution bound.
pub(crate) async fn delegate_record_until(
    target: &str,
    objective: &str,
    capability: Option<&str>,
    input: Value,
    deadline_ms: u64,
) -> Result<federation::DelegationRecord, ToolError> {
    let runtime = runtime()?;
    let node = runtime.node();
    let target = resolve_peer(target, &enrolled_peers()?)?;
    let capability = capability
        .map(str::parse::<CapabilityId>)
        .transpose()
        .map_err(|error| ToolError::InvalidInput(error.to_string()))?;
    let contract = capability.as_ref().map(|capability| {
        json!({
            "capability": capability.to_string(),
            "input": input,
        })
        .to_string()
    });
    let request = DelegationRequest {
        id: DelegationId::new(agent_request_id("agent")),
        parent: None,
        target: target.clone(),
        objective: objective.to_string(),
        capabilities: capability.into_iter().collect(),
        operations: Vec::new(),
        resources: Vec::new(),
        deadline_ms: Some(deadline_ms),
        allow_sub_delegation: false,
        result_contract: contract,
        trace_id: None,
        span_id: None,
    };
    node.delegate(&target, request, &context())
        .await
        .map_err(|error| ToolError::Failed(error.to_string()))
}

/// A request id no two calls can share, whatever the clock says.
fn agent_request_id(prefix: &str) -> String {
    format!("{prefix}-{}", uuid::Uuid::new_v4())
}

/// Ask a peer to own a task.
pub(crate) async fn create_peer_task(
    target: &str,
    request: federation::TaskCreateRequest,
) -> Result<federation::FederatedTask, ToolError> {
    let runtime = runtime()?;
    let node = runtime.node();
    let target = resolve_peer(target, &enrolled_peers()?)?;
    node.create_task(&target, request, &context())
        .await
        .map_err(|error| ToolError::Failed(error.to_string()))
}

/// Read a peer-owned task.
pub(crate) async fn peer_task_status(
    target: &str,
    id: &str,
) -> Result<federation::FederatedTask, ToolError> {
    let runtime = runtime()?;
    let node = runtime.node();
    let target = resolve_peer(target, &enrolled_peers()?)?;
    node.task_status(&target, id, &context())
        .await
        .map_err(|error| ToolError::Failed(error.to_string()))
}

/// Cancel a peer-owned task.
pub(crate) async fn cancel_peer_task(
    target: &str,
    id: &str,
) -> Result<federation::FederatedTask, ToolError> {
    let runtime = runtime()?;
    let node = runtime.node();
    let target = resolve_peer(target, &enrolled_peers()?)?;
    node.cancel_task(&target, id, &context())
        .await
        .map_err(|error| ToolError::Failed(error.to_string()))
}

/// Wait for a peer-owned task to settle and return its final record.
pub(crate) async fn await_peer_task(
    target: &str,
    id: &str,
    wait: u64,
) -> Result<federation::FederatedTask, ToolError> {
    let target = resolve_peer(target, &enrolled_peers()?)?;
    await_peer_task_inner(&target, id, wait.saturating_mul(1_000)).await
}

/// The same wait over a peer already resolved, in the caller's milliseconds.
async fn await_peer_task_inner(
    target: &NodeId,
    id: &str,
    wait_ms: u64,
) -> Result<federation::FederatedTask, ToolError> {
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    let mut interval = Duration::from_millis(200);
    loop {
        let task = peer_task_status(target.as_str(), id).await?;
        if matches!(
            task.state,
            federation::FederatedTaskState::Queued | federation::FederatedTaskState::Running
        ) {
            let now = Instant::now();
            if now < deadline {
                tokio::time::sleep(interval.min(deadline.saturating_duration_since(now))).await;
                interval = interval.mul_f32(1.5).min(Duration::from_secs(2));
                continue;
            }
        }
        return Ok(task);
    }
}

/// Cancel a delegation on its peer. The task executor uses this; the tool has
/// its own arm because it returns the record.
pub(crate) async fn cancel_delegation(target: &str, id: &str) -> Result<(), ToolError> {
    let runtime = runtime()?;
    let node = runtime.node();
    let target = resolve_peer(target, &enrolled_peers()?)?;
    let delegation = DelegationId::new(id.to_string());
    node.cancel_delegation(&target, &delegation, &context())
        .await
        .map_err(|error| ToolError::Failed(error.to_string()))?;
    Ok(())
}

/// How much one delivered message may cost the peer's turn.
const MAIL_BUDGET_STEPS: u32 = 24;
const MAIL_BUDGET_TOKENS: u64 = 64_000;
const MAIL_DEADLINE_MS: u64 = 120_000;

/// The peers this agent may write to, as mailbox addresses.
pub(crate) fn peer_addresses() -> Result<Vec<(String, String)>, ToolError> {
    Ok(enrolled_peers()?
        .into_iter()
        .map(|(node, name)| {
            let short = short_node(&node);
            match name {
                Some(name) => (format!("peer:{name}"), format!("{name} ({short})")),
                None => (format!("peer:{short}"), short),
            }
        })
        .collect())
}

/// Peer task ids already shown to each reading address.
fn shown() -> &'static std::sync::Mutex<std::collections::BTreeMap<String, VecDeque<String>>> {
    static SHOWN: OnceLock<std::sync::Mutex<std::collections::BTreeMap<String, VecDeque<String>>>> =
        OnceLock::new();
    SHOWN.get_or_init(|| std::sync::Mutex::new(std::collections::BTreeMap::new()))
}

/// How many shown ids one address is remembered by.
const SHOWN_CAP: usize = 512;

/// The newest `limit` ids this address has not been shown yet, recorded as shown.
fn unseen(seen: &mut VecDeque<String>, ids: &[String], limit: usize) -> Vec<String> {
    let fresh: Vec<String> = ids
        .iter()
        .filter(|id| !seen.contains(id))
        .take(limit)
        .cloned()
        .collect();
    for id in &fresh {
        seen.push_back(id.clone());
    }
    while seen.len() > SHOWN_CAP {
        seen.pop_front();
    }
    fresh
}

/// Mail peers left on this node, newest first, reported once per address.
pub(crate) fn inbound_mail(address: &str, limit: usize) -> Vec<Value> {
    let Some(runtime) = crate::federation_node::running() else {
        return Vec::new();
    };
    let own = runtime.node_id();
    let tasks = runtime.node().tasks();
    let Ok(queue) = tasks.read() else {
        return Vec::new();
    };
    let mut rows: Vec<&federation::FederatedTask> = queue
        .iter()
        .filter(|task| task.origin != own.as_str())
        .collect();
    rows.sort_by_key(|task| std::cmp::Reverse(task.created_ms));
    let ids: Vec<String> = rows.iter().map(|task| task.id.clone()).collect();
    let fresh = match shown().lock() {
        Ok(mut shown) => {
            let seen = shown.entry(address.to_string()).or_default();
            unseen(seen, &ids, limit)
        }
        Err(_) => ids.into_iter().take(limit).collect(),
    };
    rows.retain(|task| fresh.contains(&task.id));
    rows.into_iter()
        .map(|task| {
            json!({
                "from": format!("peer:{}", short_id(&task.origin)),
                "task": task.id,
                "state": task_state(task.state),
                "objective": clip(&task.objective, 600),
                "result": task.result.as_deref().map(|text| clip(text, 1_200)),
                "error": task.error.as_deref().map(|text| clip(text, 400)),
                "created_ms": task.created_ms,
            })
        })
        .collect()
}

/// Deliver one message to a peer as a task it owns.
pub(crate) async fn send_peer_mail(target: &str, text: &str) -> Result<Value, ToolError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(ToolError::InvalidInput(
            "message is required and must not be empty".to_string(),
        ));
    }
    let request = federation::TaskCreateRequest {
        id: agent_request_id("mail"),
        objective: text.to_string(),
        schedule: federation::TaskSchedule::At {
            at_ms: crate::runtime::clock::now_ms(),
        },
        budget_steps: MAIL_BUDGET_STEPS,
        budget_tokens: MAIL_BUDGET_TOKENS,
        deadline_ms: MAIL_DEADLINE_MS,
    };
    let task = create_peer_task(target, request).await?;
    Ok(json!({
        "id": task.id,
        "state": task_state(task.state),
        "objective": task.objective,
    }))
}

/// How a task state is spelled to a model.
pub(crate) fn task_state(state: federation::FederatedTaskState) -> &'static str {
    use federation::FederatedTaskState;
    match state {
        FederatedTaskState::Queued => "queued",
        FederatedTaskState::Running => "running",
        FederatedTaskState::Succeeded => "succeeded",
        FederatedTaskState::Failed => "failed",
        FederatedTaskState::Cancelled => "cancelled",
    }
}

/// The short id a roster row shows instead of a full node id.
fn short_id(id: &str) -> String {
    id.chars().take(10).collect()
}

fn short_node(node: &NodeId) -> String {
    short_id(node.as_str())
}

/// One bounded slice of agent-written text.
fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    text.chars().take(limit).collect::<String>() + "…"
}

/// The delegation's snapshot for the task seam, when this node knows it.
pub(crate) fn delegation_snapshot(id: &str) -> Option<crate::extension::runs::RunSnapshot> {
    use crate::extension::runs::{RunSnapshot, RunState};
    use federation::DelegationState;
    let runtime = crate::federation_node::running()?;
    let node = runtime.node();
    let delegations = node.delegations();
    let store = delegations.read().ok()?;
    let record = store.record(&DelegationId::new(id.to_string()))?;
    let state = match record.state {
        DelegationState::Created | DelegationState::Accepted | DelegationState::Running => {
            RunState::Running
        }
        DelegationState::Succeeded => RunState::Succeeded,
        DelegationState::Failed | DelegationState::Rejected => RunState::Failed,
        DelegationState::Cancelled => RunState::Cancelled,
    };
    let result = record.result.as_ref().map(|value| match value {
        Value::String(text) => text.clone(),
        other => other
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| other.to_string()),
    });
    Some(RunSnapshot {
        id: id.to_string(),
        state,
        result,
        tokens: 0,
        steps: 0,
        error: record.error.clone(),
    })
}

/// Resolve a model-supplied target by id, name, unique id prefix, or "auto".
fn resolve_peer(raw: &str, peers: &[(NodeId, Option<String>)]) -> Result<NodeId, ToolError> {
    let raw = raw.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("auto") {
        return match peers {
            [only] => Ok(only.0.clone()),
            [] => Err(ToolError::InvalidInput(
                "no enrolled peer: ask the reader to trust a peer first".to_string(),
            )),
            many => Err(ToolError::InvalidInput(format!(
                "target is required when {} peers are enrolled; choose one of: {}",
                many.len(),
                peer_labels(peers)
            ))),
        };
    }
    if let Some((node, _)) = peers.iter().find(|(node, _)| node.as_str() == raw) {
        return Ok(node.clone());
    }
    if let Some((node, _)) = peers.iter().find(|(_, name)| {
        name.as_deref()
            .is_some_and(|name| name.eq_ignore_ascii_case(raw))
    }) {
        return Ok(node.clone());
    }
    let matches: Vec<&(NodeId, Option<String>)> = peers
        .iter()
        .filter(|(node, _)| raw.len() >= 8 && node.as_str().starts_with(raw))
        .collect();
    match matches.as_slice() {
        [only] => Ok(only.0.clone()),
        [] => Err(ToolError::InvalidInput(format!(
            "unknown peer {raw:?}; enrolled peers: {}",
            peer_labels(peers)
        ))),
        _ => Err(ToolError::InvalidInput(format!(
            "peer prefix {raw:?} is ambiguous; enrolled peers: {}",
            peer_labels(peers)
        ))),
    }
}

fn peer_labels(peers: &[(NodeId, Option<String>)]) -> String {
    if peers.is_empty() {
        return "none".to_string();
    }
    peers
        .iter()
        .map(|(node, name)| {
            let id = node.as_str();
            let short = &id[..id.len().min(10)];
            match name {
                Some(name) => format!("{name} ({short})"),
                None => short.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn enrolled_peers() -> Result<Vec<(NodeId, Option<String>)>, ToolError> {
    let runtime = runtime()?;
    let peers = runtime.node().peers();
    let store = peers
        .read()
        .map_err(|_| ToolError::Failed("the peer store is poisoned".to_string()))?;
    let own = runtime.node_id();
    Ok(store
        .iter()
        .filter(|peer| peer.enrolled(unix_ms()))
        .filter(|peer| &peer.node != own)
        .map(|peer| (peer.node.clone(), peer.note.clone()))
        .collect())
}

fn target(input: &Value) -> Result<NodeId, ToolError> {
    let raw = input.get("target").and_then(Value::as_str).unwrap_or("");
    let peers = enrolled_peers()?;
    if raw.trim().is_empty() || raw.eq_ignore_ascii_case("auto") {
        let runtime = runtime()?;
        let live: std::collections::BTreeSet<NodeId> = runtime
            .announced_peers()
            .into_iter()
            .map(|row| row.node)
            .collect();
        let reachable: Vec<(NodeId, Option<String>)> = peers
            .iter()
            .filter(|(node, _)| live.contains(node))
            .cloned()
            .collect();
        if !reachable.is_empty() {
            return resolve_peer("auto", &reachable);
        }
    }
    resolve_peer(raw, &peers)
}

/// How long a tool call waits, clamped to the bound it may honour.
fn wait_ms(input: &Value, default_ms: u64, cap_ms: u64) -> u64 {
    input
        .get("wait_ms")
        .and_then(Value::as_u64)
        .unwrap_or(default_ms)
        .min(cap_ms)
}

/// Wait for one delegation to settle, asking less often as the wait grows.
async fn await_delegation(
    node: &federation::FederationNode,
    mut record: federation::DelegationRecord,
    wait_ms: u64,
) -> Result<federation::DelegationRecord, ToolError> {
    let target = record.request.target.clone();
    let id = record.request.id.clone();
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    let mut interval = Duration::from_millis(50);
    while !record.state.is_terminal() {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let nap = interval.min(deadline.saturating_duration_since(now));
        tokio::time::sleep(nap).await;
        match node.delegation_status(&target, &id, &context()).await {
            Ok(next) => record = next,
            Err(error) => {
                return Err(ToolError::Failed(format!(
                    "delegation {} on {target} is still open, but its status could not be read: {error}; call poll_federation_delegation with this target and delegation id to keep waiting",
                    id.as_str()
                )));
            }
        }
        interval = interval.mul_f32(1.5).min(Duration::from_secs(2));
    }
    Ok(record)
}

/// Whether the request names an executable capability.
fn is_executable(record: &federation::DelegationRecord) -> bool {
    record.request.result_contract.is_some() || !record.request.capabilities.is_empty()
}

/// The tool-facing shape of one delegation.
fn delegation_result(record: &federation::DelegationRecord) -> Value {
    let executable = is_executable(record);
    let terminal = record.state.is_terminal();
    let note = if terminal {
        String::new()
    } else if !executable {
        "recorded on the peer but NOT executed: a delegation runs one capability, so pass capability and input to run work; a prose objective is queued, not run".to_string()
    } else {
        "still running: call poll_federation_delegation with this target and delegation id to keep waiting; do not submit it again".to_string()
    };
    json!({
        "target": record.request.target.to_string(),
        "delegation": record.request.id.as_str(),
        "state": format!("{:?}", record.state).to_lowercase(),
        "terminal": terminal,
        "executable": executable,
        "result": record.result,
        "error": record.error,
        "note": note,
    })
}

fn string(input: &Value, key: &str) -> Result<String, ToolError> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| ToolError::InvalidInput(format!("{key} is required")))
}

impl Tool for FederationTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> String {
        match self.name {
            "poll_federation_status" => "Federation status: node identity, enrolled peers and outstanding delegations. The rest of the family (peers, delegate, query, cancel, cleanup) is reachable through find_tool.".to_string(),
            "list_federation_peers" => "List enrolled and discovered federation peers.".to_string(),
            "spawn_federation_delegation" => "Run work on another node by naming a capability and its input. Use this whenever the user asks a peer/node/other machine to do something executable. target may be omitted when exactly one trusted peer exists. A prose objective is only queued, not run, on a peer with no language-model executor; when the answer is not ready within wait_ms, call poll_federation_delegation with the returned id instead of submitting again.".to_string(),
            "poll_federation_delegation" => "Keep waiting for work you already handed a peer: a delegation by id, or a message by the task id its send returned. It reads the owner's record and never resubmits the work; use it when spawn_federation_delegation returned terminal:false, or when a peer mail answer was not waited for.".to_string(),
            "kill_federation_delegation" => "Cancel a delegation.".to_string(),
            "poll_federation_peer_knowledge" => "Ask a peer for knowledge.".to_string(),
            "kill_federation_peer_artifacts" => "Delete artifacts on a peer.".to_string(),
            _ => String::new(),
        }
    }

    fn category(&self) -> String {
        "federation".to_string()
    }

    /// The family is callable without being advertised, except its signpost.
    fn deferred(&self) -> bool {
        self.name != "poll_federation_status"
    }

    fn json_schema(&self) -> Value {
        match self.name {
            "poll_federation_status" | "list_federation_peers" => json!({
                "type": "object",
                "properties": {}
            }),
            "spawn_federation_delegation" => json!({
                "type": "object",
                "required": ["objective"],
                "properties": {
                    "target": {"type": "string", "description": "peer id or name; omit to use the only trusted peer"},
                    "objective": {"type": "string"},
                    "capability": {"type": "string"},
                    "input": {},
                    "wait_ms": {"type": "integer"}
                }
            }),
            "poll_federation_delegation" => json!({
                "type": "object",
                "required": ["target"],
                "properties": {
                    "target": {"type": "string", "description": "peer id or name the work was sent to"},
                    "delegation": {"type": "string", "description": "the id spawn_federation_delegation returned"},
                    "task": {"type": "string", "description": "the peer task id a message was recorded as; use this instead of delegation to read a mail answer"},
                    "wait_ms": {"type": "integer", "description": "how long to wait for a terminal state; the work's own deadline still wins"}
                }
            }),
            "kill_federation_delegation" => json!({
                "type": "object",
                "required": ["target", "delegation"],
                "properties": {
                    "target": {"type": "string"},
                    "delegation": {"type": "string"}
                }
            }),
            "poll_federation_peer_knowledge" => json!({
                "type": "object",
                "required": ["target", "query"],
                "properties": {
                    "target": {"type": "string"},
                    "query": {"type": "string"},
                    "max_items": {"type": "integer"}
                }
            }),
            "kill_federation_peer_artifacts" => json!({
                "type": "object",
                "required": ["target", "uris"],
                "properties": {
                    "target": {"type": "string"},
                    "uris": {"type": "array", "items": {"type": "string"}}
                }
            }),
            _ => json!({}),
        }
    }

    fn run(&self, input: &Value) -> Result<Value, ToolError> {
        let name = self.name;
        let input = input.clone();
        crate::extension::block_on_tokio(async move { run_tool(name, &input).await })
    }
}

impl FederationTool {
    async fn execute(&self, input: &Value) -> Result<Value, ToolError> {
        let runtime = runtime()?;
        let node = runtime.node();
        match self.name {
            "poll_federation_status" => Ok(json!({
                "running": true,
                "node": runtime.node_id().to_string(),
                "name": runtime.node_name(),
                "peers": node.peers().read().map(|store| store.iter().count()).unwrap_or(0),
                "delegations": node.delegations().read().map(|store| store.iter().count()).unwrap_or(0),
                "leases": node.leases().read().map(|store| store.iter().count()).unwrap_or(0),
                "federation": runtime.federation().map(ToString::to_string),
            })),
            "list_federation_peers" => {
                let live: std::collections::BTreeSet<NodeId> = runtime
                    .announced_peers()
                    .into_iter()
                    .map(|row| row.node)
                    .collect();
                let peers = node
                    .peers()
                    .read()
                    .map(|store| {
                        store
                            .iter()
                            .filter(|peer| matches!(peer.state, federation::TrustState::Trusted))
                            .filter(|peer| peer.node != runtime.node_id().clone())
                            .map(|peer| {
                                json!({
                                    "node": peer.node.to_string(),
                                    "name": peer.note,
                                    "state": "trusted",
                                    "online": live.contains(&peer.node),
                                    "grants": peer.grants.iter().map(|grant| grant.capability.to_string()).collect::<Vec<_>>(),
                                })
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                Ok(json!({ "peers": peers }))
            }
            "spawn_federation_delegation" => {
                let objective = string(input, "objective")?;
                let wait = wait_ms(input, 20_000, 60_000);
                let deadline = unix_ms().saturating_add(wait.saturating_add(5_000).max(30_000));
                let mut selected_target = None;
                if input
                    .get("target")
                    .and_then(Value::as_str)
                    .is_none_or(|target| {
                        target.trim().is_empty() || target.eq_ignore_ascii_case("auto")
                    })
                    && let Some(decision) = self.decision.clone()
                    && let Some(capability) = input.get("capability").and_then(Value::as_str)
                {
                    let live: std::collections::BTreeSet<_> = runtime
                        .announced_peers()
                        .into_iter()
                        .filter(|record| record.expires_at_ms > unix_ms())
                        .map(|record| record.node)
                        .collect();
                    let capability_id = capability
                        .parse::<CapabilityId>()
                        .map_err(|error| ToolError::InvalidInput(error.to_string()))?;
                    // Match the sender-side authorization used by Node::delegate.
                    // Discovery proves availability only. The receiving node
                    // independently checks its grant when the request arrives.
                    let peers = {
                        let store = node.peers();
                        let store = store.read().map_err(|_| {
                            ToolError::Failed("the peer store is poisoned".to_string())
                        })?;
                        let now = unix_ms();
                        store
                            .iter()
                            .filter(|peer| &peer.node != runtime.node_id())
                            .filter(|peer| store.authorize(&peer.node, &capability_id, now).is_ok())
                            .map(|peer| (peer.node.clone(), ()))
                            .collect::<Vec<_>>()
                    };
                    let probes = peers
                        .into_iter()
                        .filter(|(node, _)| live.contains(node))
                        .map(|(peer, _)| {
                            let node = std::sync::Arc::clone(node);
                            let capability_id = capability_id.clone();
                            async move {
                                let catalogue = tokio::time::timeout(
                                    Duration::from_secs(2),
                                    node.peer_catalogue(&peer),
                                )
                                .await
                                .ok()?
                                .ok()?;
                                let descriptor = catalogue.get(&capability_id)?;
                                let description: String =
                                    descriptor.description.chars().take(512).collect();
                                Some(react::decision::DelegationTarget {
                                    id: peer.to_string(),
                                    description: format!(
                                        "Peer offering {capability_id} version {}. Published description: {description}",
                                        descriptor.version
                                    ),
                                    trusted: true,
                                    has_grant: true,
                                    within_budget: unix_ms() < deadline,
                                })
                            }
                        });
                    let candidates = futures::future::join_all(probes)
                        .await
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>();
                    if !candidates.is_empty() {
                        let eligible: std::collections::BTreeSet<_> = candidates
                            .iter()
                            .map(|candidate| candidate.id.clone())
                            .collect();
                        let mode = decision.config().mode;
                        let engine: std::sync::Arc<dyn react::decision::DecisionEngine> = decision;
                        let integration = match mode {
                            react::decision::AdoptionMode::Shadow => {
                                react::decision::DecisionIntegration::shadow(engine)
                            }
                            react::decision::AdoptionMode::Flagged => {
                                react::decision::DecisionIntegration::flagged(engine)
                            }
                        };
                        if let Some(run) = integration
                            .rank_delegation_targets(
                                react::decision::Correlation::default(),
                                &objective,
                                candidates,
                            )
                            .await
                            && run.disposition == react::decision::PolicyDisposition::AutoAdopted
                            && let Some(react::decision::Recommendation::Choice {
                                candidate_id,
                                ..
                            }) = run.recommendation
                            && eligible.contains(&candidate_id)
                        {
                            selected_target = Some(candidate_id);
                        }
                    }
                }
                let target = if let Some(selected) = selected_target {
                    resolve_peer(&selected, &enrolled_peers()?)?
                } else {
                    target(input)?
                };
                let capability = input.get("capability").and_then(Value::as_str);
                let payload = input.get("input").cloned().unwrap_or(Value::Null);
                let record = delegate_record_until(
                    &target.to_string(),
                    &objective,
                    capability,
                    payload,
                    deadline,
                )
                .await?;
                let record = if is_executable(&record) {
                    await_delegation(node.as_ref(), record, wait).await?
                } else {
                    record
                };
                Ok(delegation_result(&record))
            }
            "poll_federation_delegation" => {
                let target = target(input)?;
                let wait = wait_ms(input, 20_000, 300_000);
                if let Some(id) = input.get("task").and_then(Value::as_str) {
                    let task = await_peer_task_inner(&target, id, wait).await?;
                    return Ok(json!({
                        "target": target.to_string(),
                        "task": task.id,
                        "state": task_state(task.state),
                        "objective": clip(&task.objective, 600),
                        "result": task.result.as_deref().map(|text| clip(text, 4_000)),
                        "error": task.error.as_deref().map(|text| clip(text, 600)),
                    }));
                }
                let id = match input.get("delegation").and_then(Value::as_str) {
                    Some(id) => DelegationId::new(id.to_string()),
                    None => {
                        return Err(ToolError::InvalidInput(
                            "pass delegation (the id spawn_federation_delegation returned) or task (the id a message to a peer returned)"
                                .to_string(),
                        ));
                    }
                };
                let record = node
                    .delegation_status(&target, &id, &context())
                    .await
                    .map_err(|error| {
                        ToolError::Failed(format!(
                            "delegation {} on {target}: {error}",
                            id.as_str()
                        ))
                    })?;
                // A prose record cannot move; waiting on it would burn the
                // request for a state nobody can settle.
                let record = if is_executable(&record) {
                    await_delegation(node.as_ref(), record, wait).await?
                } else {
                    record
                };
                Ok(delegation_result(&record))
            }
            "kill_federation_delegation" => {
                let target = target(input)?;
                let delegation = DelegationId::new(string(input, "delegation")?);
                let record = node
                    .cancel_delegation(&target, &delegation, &context())
                    .await
                    .map_err(|error| ToolError::Failed(error.to_string()))?;
                serde_json::to_value(record).map_err(|error| ToolError::Failed(error.to_string()))
            }
            "poll_federation_peer_knowledge" => {
                let target = target(input)?;
                let mut query =
                    KnowledgeQuery::new(agent_request_id("agent"), KnowledgePurpose::Answer);
                query.terms = string(input, "query")?
                    .split_whitespace()
                    .map(str::to_string)
                    .collect();
                query.max_items = input
                    .get("max_items")
                    .and_then(Value::as_u64)
                    .unwrap_or(8)
                    .clamp(1, 32) as usize;
                let response = node
                    .query_knowledge(&target, &query, &context())
                    .await
                    .map_err(|error| ToolError::Failed(error.to_string()))?;
                serde_json::to_value(response).map_err(|error| ToolError::Failed(error.to_string()))
            }
            "kill_federation_peer_artifacts" => {
                let target = target(input)?;
                let uris = input
                    .get("uris")
                    .and_then(Value::as_array)
                    .ok_or_else(|| ToolError::InvalidInput("uris must be an array".to_string()))?;
                let artifacts = uris
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|uri| ArtifactRef::new(uri, uri))
                    .collect::<Vec<_>>();
                let request = ArtifactCleanupRequest::new(agent_request_id("agent"), artifacts);
                let response = node
                    .cleanup_artifacts(&target, &request, &context())
                    .await
                    .map_err(|error| ToolError::Failed(error.to_string()))?;
                serde_json::to_value(response).map_err(|error| ToolError::Failed(error.to_string()))
            }
            _ => Err(ToolError::Failed("unknown federation tool".to_string())),
        }
    }
}

async fn run_tool(name: &'static str, input: &Value) -> Result<Value, ToolError> {
    let tool = FederationTool {
        name,
        decision: None,
    };
    tool.execute(input).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use federation::NodeIdentity;

    #[test]
    fn the_federation_bundle_has_stable_model_facing_names() {
        let names: Vec<String> = FederationTool::bundle()
            .iter()
            .map(|tool| tool.name().to_string())
            .collect();
        assert_eq!(
            names,
            [
                "poll_federation_status",
                "list_federation_peers",
                "list_federation_capabilities",
                "spawn_federation_delegation",
                "poll_federation_delegation",
                "kill_federation_delegation",
                "poll_federation_peer_knowledge",
                "kill_federation_peer_artifacts",
            ]
        );
    }

    #[test]
    fn a_request_id_is_unique_within_a_millisecond() {
        let ids: std::collections::BTreeSet<String> =
            (0..1_000).map(|_| agent_request_id("agent")).collect();
        assert_eq!(ids.len(), 1_000, "no two calls share a request id");
    }

    #[test]
    fn wait_is_clamped_to_the_bound_a_call_may_honour() {
        assert_eq!(wait_ms(&json!({}), 20_000, 60_000), 20_000);
        assert_eq!(wait_ms(&json!({"wait_ms": 5}), 20_000, 60_000), 5);
        assert_eq!(
            wait_ms(&json!({"wait_ms": 999_999}), 20_000, 60_000),
            60_000
        );
    }

    fn a_delegation(
        state: federation::DelegationState,
        executable: bool,
    ) -> federation::DelegationRecord {
        let node = NodeIdentity::from_seed([9u8; 32]).node_id();
        federation::DelegationRecord {
            origin: None,
            request: federation::DelegationRequest {
                id: DelegationId::new("agent-test"),
                parent: None,
                target: node,
                objective: "look around".to_string(),
                capabilities: if executable {
                    vec!["builtin/read_file".parse().expect("capability")]
                } else {
                    Vec::new()
                },
                operations: Vec::new(),
                resources: Vec::new(),
                deadline_ms: None,
                allow_sub_delegation: false,
                result_contract: executable.then(|| "{}".to_string()),
                trace_id: None,
                span_id: None,
            },
            state,
            updated_at_ms: 1,
            result: None,
            error: None,
        }
    }

    #[test]
    fn a_prose_delegation_is_reported_as_queued_not_run() {
        let payload =
            delegation_result(&a_delegation(federation::DelegationState::Accepted, false));
        assert_eq!(payload["terminal"], false);
        assert_eq!(payload["executable"], false);
        assert!(
            payload["note"]
                .as_str()
                .expect("note")
                .contains("NOT executed"),
            "{payload}"
        );
    }

    #[test]
    fn a_running_delegation_points_at_await_instead_of_resubmitting() {
        let payload = delegation_result(&a_delegation(federation::DelegationState::Running, true));
        assert_eq!(payload["terminal"], false);
        assert!(
            payload["note"]
                .as_str()
                .expect("note")
                .contains("poll_federation_delegation"),
            "{payload}"
        );
    }

    #[test]
    fn delegate_names_its_target_and_objective() {
        let tool = FederationTool {
            decision: None,
            name: "spawn_federation_delegation",
        };
        let schema = tool.json_schema();
        assert_eq!(schema["required"][0], "objective");
        assert!(schema["properties"]["target"].is_object());
    }

    #[test]
    fn await_takes_a_delegation_or_a_mail_task() {
        let tool = FederationTool {
            decision: None,
            name: "poll_federation_delegation",
        };
        let schema = tool.json_schema();
        assert_eq!(schema["required"], json!(["target"]));
        assert!(
            schema["properties"]["delegation"].is_object()
                && schema["properties"]["task"].is_object(),
            "both ids settle the same tool: {schema}"
        );
    }

    #[test]
    fn peer_mail_is_reported_once_per_reading_address() {
        let mut seen = VecDeque::new();
        let ids: Vec<String> = (0..3).map(|i| format!("mail-{i}")).collect();
        assert_eq!(
            unseen(&mut seen, &ids, 5),
            ids,
            "the first read reports every peer task"
        );
        assert!(
            unseen(&mut seen, &ids, 5).is_empty(),
            "a second read reports no peer mail again"
        );
        let later = vec!["mail-3".to_string()];
        assert_eq!(
            unseen(&mut seen, &later, 5),
            later,
            "mail that arrives later is still news"
        );
    }

    #[test]
    fn a_peer_name_resolves_to_its_node_id() {
        let node = NodeIdentity::from_seed([7u8; 32]).node_id();
        let peers = vec![(node.clone(), Some("provider".to_string()))];
        assert_eq!(resolve_peer("provider", &peers).expect("name"), node);
        assert_eq!(resolve_peer("PROVIDER", &peers).expect("case"), node);
        assert_eq!(resolve_peer("auto", &peers).expect("auto"), node);
        assert_eq!(
            resolve_peer(&node.as_str()[..10], &peers).expect("prefix"),
            node
        );
        let error = resolve_peer("node-b", &peers).expect_err("unknown");
        assert!(error.to_string().contains("provider"), "{error}");
    }
}
