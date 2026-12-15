//! One turn's context assembly, shared by both interfaces.

use agent::Agent;
use react::llm::Content;

use crate::context::{RuntimeFacts, TimeFacts};
use crate::context_assembly::MemoryState;
use crate::model::ContextInjection;

/// The live plan block for one turn, when the agent has a plan.
pub(crate) fn plan_context_block(agent: &Agent) -> Option<crate::context_assembly::ContextBlock> {
    let plan = crate::context::render_plan(&agent.plan_items())?;
    Some(crate::context_assembly::ContextBlock {
        source: crate::context_assembly::ContextSource::Plan,
        trust: crate::context_assembly::ContextSource::Plan.trust(),
        token_estimate: agent::agent::context::estimate_tokens(&plan),
        provenance: Some("plan".to_string()),
        text: plan,
    })
}

/// The live roster of this conversation's child runs, when it has any.
pub(crate) fn agents_context_block(
    headers: &[crate::subagent::SubagentHeader],
) -> Option<crate::context_assembly::ContextBlock> {
    let roster = crate::context::render_agents(headers)?;
    Some(crate::context_assembly::ContextBlock {
        source: crate::context_assembly::ContextSource::Subagents,
        trust: crate::context_assembly::ContextSource::Subagents.trust(),
        token_estimate: agent::agent::context::estimate_tokens(&roster),
        provenance: Some("subagents".to_string()),
        text: roster,
    })
}

/// Build, inject and report one turn's context.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn prepare(
    agent: &Agent,
    request_view: Option<&agent::agent::contributions::AgentRequestView>,
    input: &Content,
    facts: &RuntimeFacts,
    time: &TimeFacts,
    memory_state: MemoryState,
    persona_complete: bool,
    session: &str,
    transcript_len: usize,
    agents: Option<&crate::subagent::SubagentRegistry>,
) -> Vec<ContextInjection> {
    let context = crate::context::TurnContext::from_facts_at(facts, false, time);
    {
        let mut injections: Vec<crate::model::ContextInjection> = Vec::new();
        let assembly = match request_view {
            Some(view) => agent.assemble_prompt_for_view(input, view).await,
            None => agent.assemble_prompt(input).await,
        };
        // Retrieved memory is not part of the system prompt: it rides
        // the provider request's untrusted context channel.
        let persona = assembly.base_prompt.clone();
        let recall = crate::context_assembly::MemoryRecallInfo::from_agent(&assembly.memory);

        let mut blocks = vec![crate::context_assembly::ContextBlock {
            source: crate::context_assembly::ContextSource::Persona,
            trust: crate::context_assembly::ContextSource::Persona.trust(),
            text: assembly.base_prompt.clone(),
            token_estimate: agent::agent::context::estimate_tokens(&assembly.base_prompt),
            provenance: Some("persona".to_string()),
        }];
        if !context.snapshot.is_empty() {
            blocks.push(crate::context_assembly::ContextBlock {
                source: crate::context_assembly::ContextSource::HostRuntime,
                trust: crate::context_assembly::ContextSource::HostRuntime.trust(),
                text: context.snapshot.clone(),
                token_estimate: agent::agent::context::estimate_tokens(&context.snapshot),
                provenance: Some("runtime-context".to_string()),
            });
        }
        if let Some(block) = plan_context_block(agent) {
            blocks.push(block);
        }
        let roster = agents
            .map(|registry| registry.headers_for(session))
            .and_then(|headers| agents_context_block(&headers));
        let roster_text = roster
            .as_ref()
            .map(|block| block.text.clone())
            .unwrap_or_default();
        if let Some(block) = roster {
            blocks.push(block);
        }
        if !context.time_context.is_empty() {
            blocks.push(crate::context_assembly::ContextBlock {
                source: crate::context_assembly::ContextSource::TimeContext,
                trust: crate::context_assembly::ContextSource::TimeContext.trust(),
                text: context.time_context.clone(),
                token_estimate: agent::agent::context::estimate_tokens(&context.time_context),
                provenance: Some("time-context".to_string()),
            });
        }
        if let Some(instructions) = &context.instructions {
            blocks.push(crate::context_assembly::ContextBlock {
                source: crate::context_assembly::ContextSource::WorkspaceInstructions,
                trust: crate::context_assembly::ContextSource::WorkspaceInstructions.trust(),
                text: instructions.clone(),
                token_estimate: agent::agent::context::estimate_tokens(instructions),
                provenance: Some("AGENTS.md".to_string()),
            });
        }
        if let Some(block) =
            crate::context_assembly::memory_block(&recall, assembly.memory.block.as_deref())
        {
            blocks.push(block);
        }
        let task_text = input.as_text().unwrap_or_default();
        let tool_names = request_view.map_or_else(
            || agent.capability_tool_names(),
            |view| agent.capability_tool_names_for_view(view),
        );
        let conditional_prompts = request_view.map_or_else(
            || agent.conditional_prompts(),
            |view| agent.conditional_prompts_for_view(view),
        );
        let extension_plan = crate::extension::activation::activate(
            &conditional_prompts,
            task_text,
            &tool_names,
        );
        let mut extension_omissions = Vec::new();
        for active in &extension_plan.active {
            for selected in &active.prompts {
                let prompt = &selected.prompt;
                let text = crate::extension::activation::render(active, selected);
                blocks.push(crate::context_assembly::ContextBlock {
                    source: crate::context_assembly::ContextSource::Extension,
                    trust: crate::context_assembly::ContextSource::Extension.trust(),
                    token_estimate: agent::agent::context::estimate_tokens(&text),
                    provenance: Some(format!(
                        "ext:{}@{}#{}#{}",
                        active.owner, active.version, prompt.id, prompt.kind
                    )),
                    text: text.clone(),
                });
                injections.push(crate::model::ContextInjection {
                    kind: "extension".to_string(),
                    content: text,
                    source: format!("{}@{}#{}", active.owner, active.version, prompt.id),
                });
                log::debug!(
                    target: "bsh::context",
                    "extension context active: {}@{}#{} kind={} reason={} bytes={}",
                    active.owner,
                    active.version,
                    prompt.id,
                    prompt.kind,
                    selected.reason,
                    prompt.text.len()
                );
            }
        }
        for omission in &extension_plan.omissions {
            extension_omissions.push(crate::context_assembly::ContextOmission {
                source: crate::context_assembly::ContextSource::Extension,
                provenance: format!(
                    "ext:{}@{}#{}#{}",
                    omission.owner, omission.version, omission.contribution, omission.kind
                ),
                reason: omission.reason.clone(),
                tokens: omission.bytes / 4,
            });
            log::debug!(
                target: "bsh::context",
                "extension context omitted: {}@{}#{} reason={}",
                omission.owner,
                omission.version,
                omission.contribution,
                omission.reason
            );
        }
        let instruction_sources = context
            .instructions
            .as_deref()
            .map(|_| crate::instructions::sources(std::path::Path::new(&facts.cwd)).join(","));
        // A content identity is opt-in: the key never lives in the
        // repository, so logs cannot be dictionary-attacked by default.
        let content_key = std::env::var("BSH_CONTEXT_CONTENT_KEY")
            .ok()
            .filter(|value| !value.is_empty())
            .map(String::into_bytes);
        let content_key_id = std::env::var("BSH_CONTEXT_CONTENT_KEY_ID")
            .ok()
            .filter(|value| !value.is_empty());
        let persona_version = match content_key.as_deref() {
            Some(key) => crate::context_assembly::keyed_digest(key, &assembly.base_prompt),
            None => format!(
                "chars:{}:tokens:{}",
                assembly.base_prompt.chars().count(),
                agent::agent::context::estimate_tokens(&assembly.base_prompt)
            ),
        };
        let system_prompt_version = match content_key.as_deref() {
            Some(key) => crate::context_assembly::keyed_digest(
                key,
                &format!(
                    "{}\n{}",
                    assembly.base_prompt,
                    context.instructions.as_deref().unwrap_or("")
                ),
            ),
            None => format!(
                "prompt-chars:{}",
                assembly.base_prompt.chars().count()
                    + context
                        .instructions
                        .as_deref()
                        .map(str::chars)
                        .map(Iterator::count)
                        .unwrap_or(0)
            ),
        };
        let runtime_config = crate::context_assembly::digest_text(
            &serde_json::json!({
                "temperature": agent.config().temperature,
                "max_tokens": agent.config().max_tokens,
                "reasoning_effort": agent.config().reasoning_effort,
                "api_mode": agent.config().api_mode,
            })
            .to_string(),
        );
        // Identity inputs are derived from the actual advertised tools,
        // adapter and memory revision, not hard-coded labels (#432).
        let tools_for_request = request_view.map_or_else(
            || agent.all_tools(),
            |view| agent.all_tools_for_view(view),
        );
        let tool_schema_digest = crate::context_assembly::digest_text(
            &serde_json::to_string(&tools_for_request).unwrap_or_default(),
        );
        let memory_revision = (!recall.records.is_empty())
            .then(|| crate::context_assembly::digest_text(&recall.records.join(",")));
        let versions = crate::context_assembly::SourceVersions {
            persona: Some(persona_version),
            workspace_instructions: context.instructions.as_deref().map(|text| {
                format!(
                    "{}:{}",
                    crate::context_assembly::digest_text(text),
                    instruction_sources.as_deref().unwrap_or("-")
                )
            }),
            memory_records: recall.records.clone(),
            tool_guidance: Some(format!("tools:{tool_schema_digest}")),
            provider: Some(agent.config().model.clone()),
            provider_adapter: Some(format!(
                "{}:{}:react-{}",
                agent
                    .config()
                    .model
                    .split_once('/')
                    .map(|(vendor, _)| vendor)
                    .unwrap_or("openai"),
                agent.config().api_mode,
                react::llm::ADAPTER_VERSION
            )),
            provider_endpoint: Some(format!(
                "endpoint:{}",
                crate::context_assembly::digest_text(&agent.config().base_url)
            )),
            api_mode: Some(agent.config().api_mode.clone()),
            tool_schema: Some(tool_schema_digest),
            tool_schema_revision: Some("tool-definitions-v1".to_string()),
            memory_revision,
            memory_schema: Some(agent::memory::RECORD_SCHEMA.to_string()),
            system_prompt: Some(system_prompt_version),
            runtime_config: Some(runtime_config),
            session: Some(session.to_string()),
            session_state: Some(format!("messages:{}", transcript_len)),
            turn: Some(time.turn as u64),
        };
        let snapshot = crate::context_assembly::AssemblySnapshot::build(
            blocks,
            versions,
            content_key
                .as_deref()
                .map(|key| (key, content_key_id.as_deref())),
        )
        .with_omissions(extension_omissions);
        crate::context::inject_snapshot(agent, &snapshot);
        agent.set_provider_request(Some(snapshot.typed_provider_request()));

        let mut report = crate::context_assembly::assemble_report(
            persona_complete,
            &assembly.base_prompt,
            &persona,
            &context.snapshot,
            &context.time_context,
            context.instructions.as_deref(),
            &memory_state,
            &recall,
            agent::agent::context::estimate_tokens(input.as_text().unwrap_or_default()),
        );
        report.composition_fingerprint = snapshot.fingerprint().composition.clone();
        report.content_fingerprint = snapshot.fingerprint().content.clone();
        // Extension inclusion/omission, from the same selection that
        // built the blocks and the manifest (issue #436).
        for active in &extension_plan.active {
            for selected in &active.prompts {
                let bytes = selected.prompt.text.len();
                report.estimated_tokens = report.estimated_tokens.saturating_add(bytes / 4);
                report.sources.push(crate::context_assembly::SourceStatus {
                    source: crate::context_assembly::ContextSource::Extension,
                    included: true,
                    reason: Some(format!(
                        "{}@{}#{}: {}",
                        active.owner, active.version, selected.prompt.id, selected.reason
                    )),
                    tokens: bytes / 4,
                });
            }
        }
        for omission in snapshot.omissions() {
            report.sources.push(crate::context_assembly::SourceStatus {
                source: crate::context_assembly::ContextSource::Extension,
                included: false,
                reason: Some(format!("{}: {}", omission.provenance, omission.reason)),
                tokens: omission.tokens,
            });
        }
        log::info!(
            target: "bsh::context",
            "context assembly: persona_complete={} memory={} retrieval_hits={} est_tokens={} snapshot_tokens={} fingerprint={} snapshot_fingerprint={} content_fingerprint={} retrieval_skip={}",
            report.persona_complete,
            report.memory.label(),
            report.retrieval_hits,
            report.estimated_tokens,
            snapshot.total_tokens(),
            report.composition_fingerprint.get(..16).unwrap_or(&report.composition_fingerprint),
            snapshot.fingerprint().composition_short(),
            report.content_fingerprint.as_deref().map(|value| &value[..16.min(value.len())]).unwrap_or("-"),
            report.retrieval_skip.as_deref().unwrap_or("none")
        );
        // The memory block's provenance, read from the snapshot itself.
        if let Some(block) = snapshot.block(crate::context_assembly::ContextSource::RetrievedMemory)
        {
            log::debug!(
                target: "bsh::context",
                "retrieved memory block: trust={:?} tokens={} provenance={}",
                block.trust,
                block.token_estimate,
                block.provenance.as_deref().unwrap_or("-")
            );
        }
        // Per-block trust and provenance, read from the snapshot itself.
        for block in snapshot.blocks() {
            log::debug!(
                target: "bsh::context",
                "context block: {} trust={:?} tokens={} provenance={}",
                block.source.label(),
                block.trust,
                block.token_estimate,
                block.provenance.as_deref().unwrap_or("-")
            );
        }
        for status in &report.sources {
            log::debug!(
                target: "bsh::context",
                "context source: {} included={} trust={:?} tokens={} reason={}",
                status.source.label(),
                status.included,
                status.source.trust(),
                status.tokens,
                status.reason.as_deref().unwrap_or("-")
            );
        }

        if !persona.trim().is_empty() {
            injections.push(crate::model::ContextInjection {
                kind: "persona".to_string(),
                content: persona,
                source: "persona".to_string(),
            });
        }
        if !context.snapshot.is_empty() {
            injections.push(crate::model::ContextInjection {
                kind: "context".to_string(),
                content: context.snapshot.clone(),
                source: "runtime-context".to_string(),
            });
        }
        if !roster_text.is_empty() {
            injections.push(crate::model::ContextInjection {
                kind: "agents".to_string(),
                content: roster_text,
                source: "subagents".to_string(),
            });
        }
        if !context.time_context.is_empty() {
            injections.push(crate::model::ContextInjection {
                kind: "time".to_string(),
                content: context.time_context.clone(),
                source: "time-context".to_string(),
            });
        }
        if let Some(instructions) = &context.instructions {
            // Name the producer the way the reference does: the file the
            // instructions came from (AGENTS.md), not a generic kind.
            let source = crate::instructions::sources(std::path::Path::new(&facts.cwd)).join(", ");
            injections.push(crate::model::ContextInjection {
                kind: "instructions".to_string(),
                content: instructions.clone(),
                source,
            });
        }
        injections
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The roster rides in the request AND draws as its own inject event: the
    /// reader seeing only persona/runtime/time/AGENTS.md had no way to tell the
    /// agent-state block was there at all.
    #[test]
    fn the_roster_is_reported_as_its_own_injection() {
        let provider = std::sync::Arc::new(agent::agent::agentic::LlmProvider::new());
        let agent = Agent::new(agent::AgentConfig::default(), provider);
        let registry = crate::subagent::SubagentRegistry::default();
        registry.begin("sess", "sess", 1, 0, "Census", "count the modules");
        let facts = RuntimeFacts {
            cwd: String::new(),
            confined: true,
            sandbox_reason: None,
            permission: "workspace-write".to_string(),
            preset: String::new(),
            presets_disabled: false,
        };
        let time = TimeFacts {
            turn: 1,
            elapsed: None,
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let injections = rt.block_on(prepare(
            &agent,
            None,
            &react::llm::Content::Text("check the census".to_string()),
            &facts,
            &time,
            MemoryState::Disabled,
            true,
            "sess",
            1,
            Some(&registry),
        ));
        let roster = injections
            .iter()
            .find(|injection| injection.kind == "agents")
            .unwrap_or_else(|| panic!("{injections:?}"));
        assert_eq!(roster.source, "subagents");
        assert!(
            roster
                .content
                .starts_with(crate::context::AGENTS_CONTEXT_PREAMBLE),
            "{}",
            roster.content
        );
        assert!(roster.content.contains("Census"), "{}", roster.content);
        // The transcript reads the kind back to the source it came from, so the
        // event keeps its trust boundary.
        assert_eq!(
            crate::context_assembly::ContextSource::from_injection_kind(&roster.kind),
            Some(crate::context_assembly::ContextSource::Subagents)
        );
    }

    /// A conversation with no child runs reports no roster event.
    #[test]
    fn a_conversation_without_children_reports_no_roster() {
        let provider = std::sync::Arc::new(agent::agent::agentic::LlmProvider::new());
        let agent = Agent::new(agent::AgentConfig::default(), provider);
        let facts = RuntimeFacts {
            cwd: String::new(),
            confined: true,
            sandbox_reason: None,
            permission: "workspace-write".to_string(),
            preset: String::new(),
            presets_disabled: false,
        };
        let time = TimeFacts {
            turn: 1,
            elapsed: None,
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let injections = rt.block_on(prepare(
            &agent,
            None,
            &react::llm::Content::Text("hello".to_string()),
            &facts,
            &time,
            MemoryState::Disabled,
            true,
            "sess",
            1,
            None,
        ));
        assert!(
            injections
                .iter()
                .all(|injection| injection.kind != "agents"),
            "{injections:?}"
        );
    }
}
