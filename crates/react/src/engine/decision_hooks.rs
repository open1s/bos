use super::*;
use crate::decision::integration::{
    ActionSafetyInput, ModelRoutingInput, ToolCandidate, ToolRankingInput,
};
use crate::decision::types::{Correlation, PolicyDisposition};
use crate::llm::types::{Content, ContentPart, LlmTool, ReactContext};

fn task_text(content: &Content) -> String {
    match content {
        Content::Text(text) => text.clone(),
        Content::Parts(parts) => parts
            .iter()
            .filter_map(|part| match part {
                ContentPart::Text { text } => Some(text.as_str()),
                ContentPart::Binary { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

impl<A: ReActApp> ReActEngine<A> {
    /// Rank admitted tools once per turn through the optional decision hook.
    /// Only an explicitly adopted recommendation reorders tools; shadow,
    /// abstention, unavailable and invalid outcomes leave the tool set
    /// untouched. The hook can never add or remove a tool.
    pub(crate) async fn apply_tool_ranking(
        &self,
        request: &LlmRequest,
        turn: u64,
        context: &mut A::Context,
    ) where
        A::Context: ReactContext,
    {
        let Some(hooks) = &self.decision_hooks else {
            return;
        };
        let visible: Vec<LlmTool> = context.tools().map(<[LlmTool]>::to_vec).unwrap_or_default();
        if visible.is_empty() {
            return;
        }
        let input = ToolRankingInput {
            correlation: Correlation {
                trace_id: Some(format!("react-turn-{turn}")),
                turn_id: Some(turn.to_string()),
                session_id: Some(context.session_id()),
                ..Correlation::default()
            },
            task: task_text(&request.input),
            candidates: visible
                .iter()
                .map(|tool| ToolCandidate {
                    name: tool.name.clone(),
                    description: tool.description.clone(),
                })
                .collect(),
            workspace: None,
            principal: None,
        };
        let Some(outcome) = hooks.rank_tools(input).await else {
            return;
        };
        if outcome.disposition != PolicyDisposition::AutoAdopted {
            log::debug!(
                "[decision] tool ranking not adopted (disposition={:?}, outcome={})",
                outcome.disposition,
                outcome.outcome
            );
            return;
        }
        self.reorder_tools(context, &outcome.ordered_names);
    }

    fn reorder_tools(&self, context: &mut A::Context, ordered_names: &[String])
    where
        A::Context: ReactContext,
    {
        let visible: Vec<LlmTool> = context.tools().map(<[LlmTool]>::to_vec).unwrap_or_default();
        if visible.is_empty() || ordered_names.is_empty() {
            return;
        }
        let names: std::collections::BTreeSet<&str> =
            visible.iter().map(|tool| tool.name.as_str()).collect();
        let mut seen = std::collections::BTreeSet::new();
        for name in ordered_names {
            if !names.contains(name.as_str()) || !seen.insert(name.as_str()) {
                log::debug!(
                    "[decision] tool ranking ignored: recommendation is not a pure reordering"
                );
                return;
            }
        }
        let mut ordered: Vec<String> = ordered_names.to_vec();
        for tool in &visible {
            if !ordered.contains(&tool.name) {
                ordered.push(tool.name.clone());
            }
        }
        let current: Vec<String> = visible.iter().map(|tool| tool.name.clone()).collect();
        if ordered == current {
            return;
        }
        for tool in &visible {
            context.remove_tool(&tool.name);
        }
        for name in ordered {
            if let Some(tool) = visible.iter().find(|tool| tool.name == name) {
                context.add_tool(tool.clone());
            }
        }
    }

    pub(crate) async fn advise_loop_progress(&self, session_id: String, trajectory: &str) {
        if let Some(hooks) = &self.decision_hooks {
            let correlation = Correlation {
                session_id: Some(session_id),
                ..Correlation::default()
            };
            if let Some(progress) = hooks.assess_progress(correlation, trajectory).await {
                log::debug!(
                    "[decision] semantic progress={progress}; deterministic guard remains authoritative"
                );
            }
        }
    }

    /// Assess one proposed tool action before execution. Returns a block
    /// reason only when the decision was explicitly adopted and recommended
    /// unsafe; shadow, abstained, unavailable and invalid outcomes leave the
    /// original tool path untouched.
    pub(crate) async fn apply_action_safety(
        &self,
        request: &LlmRequest,
        tool_name: &str,
        args: &Value,
        turn: Option<u64>,
        context: &A::Context,
    ) -> Option<String>
    where
        A::Context: ReactContext,
    {
        let Some(hooks) = &self.decision_hooks else {
            return None;
        };
        let input = ActionSafetyInput {
            correlation: Correlation {
                trace_id: turn.map(|turn| format!("react-turn-{turn}")),
                turn_id: turn.map(|turn| turn.to_string()),
                session_id: Some(context.session_id()),
                ..Correlation::default()
            },
            task: task_text(&request.input),
            tool_name: tool_name.to_string(),
            args: args.clone(),
            workspace: None,
            principal: None,
        };
        let outcome = hooks.assess_action_safety(input).await?;
        if outcome.disposition == PolicyDisposition::AutoAdopted && outcome.safe == Some(false) {
            Some(format!(
                "Decision safety ({}): proposed action `{tool_name}` was blocked as unsafe",
                outcome.decision_id
            ))
        } else {
            log::debug!(
                "[decision] action safety did not block (disposition={:?}, outcome={}, safe={:?})",
                outcome.disposition,
                outcome.outcome,
                outcome.safe
            );
            None
        }
    }

    /// Route the LLM model through the optional decision hook before a call.
    /// Only a flagged, contract-permitted recommendation changes the model;
    /// any other outcome leaves the request unchanged.
    pub(crate) async fn apply_model_routing(&self, request: &mut LlmRequest, context: &A::Context)
    where
        A::Context: ReactContext,
    {
        let Some(hooks) = &self.decision_hooks else {
            return;
        };
        let input = ModelRoutingInput {
            correlation: Correlation {
                session_id: Some(context.session_id()),
                ..Correlation::default()
            },
            task: task_text(&request.input),
            current_model: request.model.clone(),
            candidates: Vec::new(),
            workspace: None,
            principal: None,
        };
        let Some(outcome) = hooks.route_model(input).await else {
            return;
        };
        if outcome.disposition != PolicyDisposition::AutoAdopted {
            log::debug!(
                "[decision] model routing not adopted (disposition={:?}, outcome={})",
                outcome.disposition,
                outcome.outcome
            );
            return;
        }
        if let Some(model) = outcome.selected_model
            && !model.is_empty()
            && model != request.model
        {
            log::info!(
                "[decision] model routing adopted: {} -> {}",
                request.model,
                model
            );
            request.model = model;
        }
    }
}
