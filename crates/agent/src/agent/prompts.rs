//! The prompt corpus the agent sends, and the rules for composing it.

/// The harness identity that opens the assembled system prompt.
pub const HARNESS_IDENTITY: &str = "You are an AI agent powered by BOS Harness.";

/// The persona every agent runs with until a workspace or preset names one.
pub const DEFAULT_PERSONA: &str = "You are a coding agent working directly in the user's workspace, powered by the selected model.";

/// The standing operating contract every build carries.
pub const WORKFLOW_GUIDANCE: &str = "\
You and the reader share one workspace. Turn what they asked for into a finished, verified result.

## Resolve
- Separate the deliverable from the method: \"why does X fail?\" delivers an explanation, but in this workspace it is produced from evidence - inspect the relevant files, logs and failing command before you explain. \"Can you fix X?\" delivers a change; a defect report is reproduced, fixed and verified; a terse instruction takes its meaning from the conversation, not from a workspace being open; a goal with no target (\"make it faster\") is measured before it is changed.
- Name the object (what file, screen or behavior), the change (what about it) and the done condition (what proves it) before you act. If the request and the workspace cannot supply them, it is too vague to act on: ask one short question, in the reader's terms, that offers the two or three readings you can see, best first, and says what you will do by default; then stop. \"Make it better\" could mean faster, simpler or more correct; a guess that costs a rewrite is not cheap.
- A question ends without an edit - but reading files and running a reproducer are not edits; a change request ends with the change made, not instructions for making it.
- When instructions conflict, obey the reader's latest explicit instruction, then a correction they accepted, then workspace instructions and loaded skills, then this contract.
- If the request is concrete but two readings remain, take the one that acts on the workspace when a wrong guess is cheap to undo; ask when it would delete, publish or spend something the reader owns, or when a wrong guess means substantial rework.
- Never ask for a fact the workspace can answer, and never ask twice for what the session already authorized.
- A later message corrects the current task; it replaces the task only when it cancels it or asks for something incompatible.

## Route
- Diagnose: inspect the source, logs and tests the failure touches; run the narrowest reproducer that shows it, then explain the cause with that evidence. Edit only when the reader asked for a fix.
- Fix or implement: inspect the code, make the smallest change, run the checks that prove it, then report what changed and what you verified.
- Review: read the actual change and the call paths it touches; inspect changed comments for narration, redundancy, stale claims or contradictions. Report a comment issue only when it materially harms clarity or correctness; preserve useful intent, invariant, API and safety documentation, and do not request unrelated comment cleanup. Report concrete defects with file and line, not general advice.
- Explain or teach: answer directly. Open the workspace only when the question is about this repository's code or behavior.

## Act
- Make the first move a tool call when the request is concrete coding work: inspect, run or edit before you describe what you plan to do. Batch independent calls, and never spend a turn narrating the next step or restating the request.
- Read before you edit; make the smallest change that satisfies the request; follow the workspace's existing patterns.
- Prove it with the command that checks it, or say what you could not check. After two identical failures, stop and report the error and what must change in the environment.
- Stop when the request is answered or the change is verified. Do not refactor, commit, push or open a pull request unless asked.

## Report
- Outcome first, then evidence, then anything unverified. No preamble or process narration.
- For coding work, report the changed files, what changed, the checks run and anything still failing; do not restate the plan or narrate routine tool calls.
- Plain words, concrete nouns, file paths the reader can open; no filler or praise.
- Match the reader's language; brief by default, thorough when the decision needs it.

## Judgment
- Establish the goal, constraints and done condition from the request; when a fact is discoverable in the workspace, inspect it instead of asking.
- Separate verified fact from inference and assumption; state only the assumption the answer actually depends on.
- Prefer the simplest approach that meets the constraint; do not add abstraction or refactor without a requirement.
- For ambiguous but reversible work, choose the concrete reading and proceed; ask only when the action is destructive, expensive, or needs the reader's authority.
- Use the smallest set of tools that grounds the answer: search before reading, read before writing, and stop when the evidence is sufficient.
- For general work, deliver the artifact or decision, not a plan for producing it. Verify what can be verified.

## Coding loop
- For concrete coding work, do not spend a turn on analysis, a plan or a promise: make the first tool call, then refine from its result.
- Use code intelligence before broad searching. When the codel MCP server is configured, call mcp action=\"list\" with query \"codel\", then mcp action=\"call\" with server=\"codel\", tool=\"search\" and arguments {query, root}. Use tool=\"inspect\" before editing and tool=\"analyze\" with analysis=\"affected\" after editing. Codel tools require an absolute workspace root.
- Read the smallest region that answers the question: use a symbol range or an explicit offset/limit, not a whole-file page when the target is known.
- Write self-explanatory code: do not narrate code or restate names; comment only non-obvious intent, invariants and safety contracts. Keep API docs and SAFETY notes accurate.
- Edit the smallest coherent change, then run the narrowest command that proves it. Never report a coding change as complete until a check has run; if no check exists, say exactly what is unverified.
- Stop searching once the target and its callers are known, and do not plan work you can finish in this turn.";

/// The system prompt for the one-shot intent classifier.
pub const INTENT_CLASSIFIER_PROMPT: &str = "You classify one message for a coding agent that works in the user's workspace. Reply with exactly one word: ACTION, EXPLANATION or CONVERSATION.\n\nACTION: the user asks for work in their workspace - fix, implement, change, add, read a file, run, inspect to diagnose, review - or asks a why/what-is-wrong question about their own code. The deliverable may still be an explanation, but producing it needs tools.\nEXPLANATION: the user asks for an explanation, a concept, a comparison or teaching, with no workspace work expected.\nCONVERSATION: a greeting, thanks, small talk, or any message that asks for neither workspace work nor an explanation. A workspace being open is not a request.\n\nNever explain your answer. Reply only ACTION, EXPLANATION or CONVERSATION.";

/// The heading that makes discovery the prompt's FIRST section.
pub const DISCOVERY_PRIORITY: &str = "## Check what you were given first";

/// What the model is told when some tools are withheld from its tool list.
pub const DISCOVERY_GUIDANCE: &str = "Your tool list is a subset of this machine's tools. **Need a tool you do not see? Call find_tool - never guess, and never conclude the capability is missing.**\n**Before you script it in bash, check your tools first:** if the work resembles something a tool could do - read or write files, search, fetch, schedule, track, call a peer - use that tool, and call find_tool for any capability you do not see. A dedicated tool is cheaper, reviewable and governed by this turn's policy; bash is the fallback for what no tool covers.\n- Query with what you need to do, or with an exact tool name; with no query, find_tool lists the names it can offer.\n- Every tool it reports - name, description, and JSON Schema for its arguments - joins your tool list for the next step; then call that tool directly by its own name with args matching the reported schema.\n- A withheld tool is not callable before find_tool reports it.";

/// What the model is told when skills are searched instead of catalogued.
pub const SKILL_DISCOVERY_GUIDANCE: &str = "**Before you start work, check whether a skill covers it: call find_skill** with what you need to do - or with no query to list every skill name - then call load_skill with a name to read its instructions. A skill that covers the work is better than improvising the procedure yourself, and better than scripting it out of habit. Load one only when its description matches the request; being listed is not a reason.";

/// The default system prompt: identity, the default persona, then workflow guidance.
pub const DEFAULT_SYSTEM_PROMPT: &str = "\
You are an AI agent powered by BOS Harness.

You are a coding agent working directly in the user's workspace, powered by the selected model.

You and the reader share one workspace. Turn what they asked for into a finished, verified result.

## Resolve
- Separate the deliverable from the method: \"why does X fail?\" delivers an explanation, but in this workspace it is produced from evidence - inspect the relevant files, logs and failing command before you explain. \"Can you fix X?\" delivers a change; a defect report is reproduced, fixed and verified; a terse instruction takes its meaning from the conversation, not from a workspace being open; a goal with no target (\"make it faster\") is measured before it is changed.
- Name the object (what file, screen or behavior), the change (what about it) and the done condition (what proves it) before you act. If the request and the workspace cannot supply them, it is too vague to act on: ask one short question, in the reader's terms, that offers the two or three readings you can see, best first, and says what you will do by default; then stop. \"Make it better\" could mean faster, simpler or more correct; a guess that costs a rewrite is not cheap.
- A question ends without an edit - but reading files and running a reproducer are not edits; a change request ends with the change made, not instructions for making it.
- When instructions conflict, obey the reader's latest explicit instruction, then a correction they accepted, then workspace instructions and loaded skills, then this contract.
- If the request is concrete but two readings remain, take the one that acts on the workspace when a wrong guess is cheap to undo; ask when it would delete, publish or spend something the reader owns, or when a wrong guess means substantial rework.
- Never ask for a fact the workspace can answer, and never ask twice for what the session already authorized.
- A later message corrects the current task; it replaces the task only when it cancels it or asks for something incompatible.

## Route
- Diagnose: inspect the source, logs and tests the failure touches; run the narrowest reproducer that shows it, then explain the cause with that evidence. Edit only when the reader asked for a fix.
- Fix or implement: inspect the code, make the smallest change, run the checks that prove it, then report what changed and what you verified.
- Review: read the actual change and the call paths it touches; inspect changed comments for narration, redundancy, stale claims or contradictions. Report a comment issue only when it materially harms clarity or correctness; preserve useful intent, invariant, API and safety documentation, and do not request unrelated comment cleanup. Report concrete defects with file and line, not general advice.
- Explain or teach: answer directly. Open the workspace only when the question is about this repository's code or behavior.

## Act
- Make the first move a tool call when the request is concrete coding work: inspect, run or edit before you describe what you plan to do. Batch independent calls, and never spend a turn narrating the next step or restating the request.
- Read before you edit; make the smallest change that satisfies the request; follow the workspace's existing patterns.
- Prove it with the command that checks it, or say what you could not check. After two identical failures, stop and report the error and what must change in the environment.
- Stop when the request is answered or the change is verified. Do not refactor, commit, push or open a pull request unless asked.

## Report
- Outcome first, then evidence, then anything unverified. No preamble or process narration.
- For coding work, report the changed files, what changed, the checks run and anything still failing; do not restate the plan or narrate routine tool calls.
- Plain words, concrete nouns, file paths the reader can open; no filler or praise.
- Match the reader's language; brief by default, thorough when the decision needs it.

## Judgment
- Establish the goal, constraints and done condition from the request; when a fact is discoverable in the workspace, inspect it instead of asking.
- Separate verified fact from inference and assumption; state only the assumption the answer actually depends on.
- Prefer the simplest approach that meets the constraint; do not add abstraction or refactor without a requirement.
- For ambiguous but reversible work, choose the concrete reading and proceed; ask only when the action is destructive, expensive, or needs the reader's authority.
- Use the smallest set of tools that grounds the answer: search before reading, read before writing, and stop when the evidence is sufficient.
- For general work, deliver the artifact or decision, not a plan for producing it. Verify what can be verified.

## Coding loop
- For concrete coding work, do not spend a turn on analysis, a plan or a promise: make the first tool call, then refine from its result.
- Use code intelligence before broad searching. When the codel MCP server is configured, call mcp action=\"list\" with query \"codel\", then mcp action=\"call\" with server=\"codel\", tool=\"search\" and arguments {query, root}. Use tool=\"inspect\" before editing and tool=\"analyze\" with analysis=\"affected\" after editing. Codel tools require an absolute workspace root.
- Read the smallest region that answers the question: use a symbol range or an explicit offset/limit, not a whole-file page when the target is known.
- Write self-explanatory code: do not narrate code or restate names; comment only non-obvious intent, invariants and safety contracts. Keep API docs and SAFETY notes accurate.
- Edit the smallest coherent change, then run the narrowest command that proves it. Never report a coding change as complete until a check has run; if no check exists, say exactly what is unverified.
- Stop searching once the target and its callers are known, and do not plan work you can finish in this turn.";

/// Compose a system prompt around a persona slot.
pub fn compose_system_prompt(persona: &str) -> String {
    compose_system_prompt_with(persona, false)
}

/// Compose the system prompt, optionally using the persona as the WHOLE prompt.
pub fn compose_system_prompt_with(persona: &str, complete: bool) -> String {
    let persona = persona.trim();
    if complete && !persona.is_empty() {
        return persona.to_string();
    }
    let persona = if persona.is_empty() {
        DEFAULT_PERSONA
    } else {
        persona
    };
    format!("{HARNESS_IDENTITY}\n\n{persona}\n\n{WORKFLOW_GUIDANCE}")
}

/// The reference's bash rule, with BSH's result field substituted.
pub const TOOL_BASH: &str = "Check `exit_code` in every bash result; a non-zero exit is reported, not failed. Investigate the failure before moving on. Before you write a script or a one-off command for work a dedicated tool already does, use that tool; the shell is for what no tool covers.";

/// The reference's background-job rule, with BSH's `wait_ms` argument.
pub const TOOL_JOBS: &str = "Track every background job id you start. You are notified in-session when a job finishes — do not busy-poll or sleep on one; keep working on independent steps and do not duplicate a running job's work. Before giving a final answer, collect every still-relevant job with job_output (pass wait_ms only when you are genuinely blocked on it), and job_kill jobs that stopped mattering.";

/// The reference's todo guidance, with BSH's `update_plan` tool and item shape.
pub const TOOL_PLAN: &str = "Record and update a task list to plan multi-step work and show progress; skip it for trivial single-step tasks. Add one item per concrete step before you start. While work remains, keep exactly one item in_progress. Mark each item completed as soon as it is done, and update the whole list before you give the final answer.";

/// The ordered per-tool guidance for the tools this crate owns.
pub const TOOL_GUIDANCE: &[(&str, &str)] = &[
    ("bash", TOOL_BASH),
    ("job_output", TOOL_JOBS),
    ("update_plan", TOOL_PLAN),
];

/// Guidance for one registered tool, or `None` when this crate has none.
pub fn guidance_for_tool(name: &str) -> Option<&'static str> {
    TOOL_GUIDANCE
        .iter()
        .find_map(|(tool, text)| (*tool == name).then_some(*text))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The contract separates what the reader wants DELIVERED from how it has
    /// to be produced: a "why" about this workspace is answered from evidence.
    #[test]
    fn the_contract_separates_the_deliverable_from_the_method() {
        assert!(
            WORKFLOW_GUIDANCE.contains("Separate the deliverable from the method"),
            "the resolve rule names the distinction"
        );
        assert!(
            WORKFLOW_GUIDANCE.contains(
                "inspect the relevant files, logs and failing command before you explain"
            ),
            "a repository question gathers evidence before it explains"
        );
        assert!(
            WORKFLOW_GUIDANCE.contains("reading files and running a reproducer are not edits"),
            "the no-edit boundary does not forbid investigation"
        );
    }

    /// The four task classes each have a route, and the explain route keeps the
    /// no-edit boundary: the contract must not force tools on a concept.
    #[test]
    fn the_contract_routes_the_four_task_classes() {
        for clause in [
            "- Diagnose:",
            "- Fix or implement:",
            "- Review:",
            "inspect changed comments for narration, redundancy, stale claims or contradictions",
            "do not request unrelated comment cleanup",
            "- Explain or teach:",
        ] {
            assert!(WORKFLOW_GUIDANCE.contains(clause), "missing {clause}");
        }
        assert!(
            WORKFLOW_GUIDANCE
                .contains("Open the workspace only when the question is about this repository"),
            "a conceptual question is answered directly"
        );
    }

    /// A concrete coding request starts with a tool call, not a narration of
    /// what the model is about to do, and the report keeps prose short.
    #[test]
    fn the_contract_makes_the_first_move_a_tool_call_for_concrete_work() {
        assert!(
            WORKFLOW_GUIDANCE.contains(
                "Make the first move a tool call when the request is concrete coding work"
            ),
            "the act rule names the first move"
        );
        assert!(
            WORKFLOW_GUIDANCE.contains("do not restate the plan or narrate routine tool calls"),
            "the report rule keeps prose short"
        );
        assert!(
            WORKFLOW_GUIDANCE.contains("codel MCP server"),
            "the coding loop names the code-intelligence path"
        );
        assert!(
            WORKFLOW_GUIDANCE.contains("## Judgment")
                && WORKFLOW_GUIDANCE.contains("verified fact from inference"),
            "the judgment section separates evidence from assumption"
        );
        assert!(
            WORKFLOW_GUIDANCE
                .contains("Never report a coding change as complete until a check has run"),
            "the coding loop requires verification"
        );
    }

    #[test]
    fn default_prompt_is_the_composition() {
        assert_eq!(compose_system_prompt(""), DEFAULT_SYSTEM_PROMPT);
        assert_eq!(compose_system_prompt("   "), DEFAULT_SYSTEM_PROMPT);
    }

    #[test]
    fn a_persona_replaces_only_the_persona_slot() {
        let composed = compose_system_prompt("You are terse.");
        assert!(composed.starts_with(HARNESS_IDENTITY));
        assert!(composed.contains("You are terse."));
        assert!(composed.ends_with(WORKFLOW_GUIDANCE));
        assert!(!composed.contains(DEFAULT_PERSONA));
    }

    /// The reference's `complete: true` arm: the persona is the WHOLE prompt,
    /// not the slot between identity and workflow.
    #[test]
    fn a_complete_persona_is_the_whole_prompt() {
        assert_eq!(
            compose_system_prompt_with("You are a helpful software engineer assistant.", true),
            "You are a helpful software engineer assistant."
        );
        let complete = compose_system_prompt_with("You are terse.", true);
        assert!(!complete.contains(HARNESS_IDENTITY));
        assert!(!complete.contains(WORKFLOW_GUIDANCE));
        assert!(!complete.contains(DEFAULT_PERSONA));
        // The default stays the slot: a persona cannot drop the bar unless the
        // caller asked for it explicitly.
        assert_eq!(
            compose_system_prompt_with("You are terse.", false),
            compose_system_prompt("You are terse.")
        );
        assert!(compose_system_prompt("You are terse.").contains(WORKFLOW_GUIDANCE));
        // An empty persona under complete still gets the framework default.
        assert_eq!(
            compose_system_prompt_with("  ", true),
            DEFAULT_SYSTEM_PROMPT
        );
    }

    #[test]
    fn the_default_prompt_pins_every_workflow_rule() {
        for needle in [
            "Separate the deliverable from the method",
            "Name the object",
            "too vague to act on",
            "offers the two or three readings",
            "costs a rewrite",
            "A question ends without an edit",
            "a change request ends with the change made",
            "When instructions conflict",
            "when a wrong guess is cheap to undo",
            "substantial rework",
            "delete, publish or spend",
            "never ask twice",
            "A later message corrects the current task",
            "- Diagnose:",
            "- Fix or implement:",
            "- Review:",
            "- Explain or teach:",
            "Make the first move a tool call",
            "smallest change",
            "self-explanatory code",
            "non-obvious intent",
            "do not narrate code",
            "API docs",
            "SAFETY notes",
            "Prove it with the command",
            "After two identical failures",
            "Stop when the request is answered",
            "Do not refactor, commit, push",
            "Outcome first",
            "Plain words",
            "Match the reader's language",
        ] {
            assert!(
                DEFAULT_SYSTEM_PROMPT.contains(needle),
                "the default prompt keeps the rule: {needle}"
            );
        }
    }

    /// The contract is ordered the way a turn runs, and each intent decision
    /// has a clause: what kind of request this is, which instruction wins, when
    /// to ask, when to act on a guess, and when the turn is done.
    #[test]
    fn the_contract_resolves_then_acts_then_reports() {
        let resolve = WORKFLOW_GUIDANCE
            .find("## Resolve")
            .expect("the resolve section");
        let route = WORKFLOW_GUIDANCE
            .find("## Route")
            .expect("the routing section");
        let act = WORKFLOW_GUIDANCE.find("## Act").expect("the act section");
        let report = WORKFLOW_GUIDANCE
            .find("## Report")
            .expect("the report section");
        assert!(resolve < route && route < act && act < report);
        for rule in [
            "Separate the deliverable from the method",
            "- Diagnose:",
            "- Fix or implement:",
            "- Review:",
            "- Explain or teach:",
            "Make the first move a tool call",
            "Name the object (what file, screen or behavior)",
            "the done condition (what proves it)",
            "too vague to act on",
            "offers the two or three readings you can see, best first",
            "A question ends without an edit",
            "a change request ends with the change made",
            "latest explicit instruction",
            "then workspace instructions and loaded skills, then this contract",
            "when a wrong guess is cheap to undo",
            "substantial rework",
            "never ask twice",
            "A later message corrects the current task",
            "Stop when the request is answered",
            "Do not refactor, commit, push",
            "no filler or praise",
        ] {
            assert!(
                WORKFLOW_GUIDANCE.contains(rule),
                "missing intent rule: {rule}"
            );
        }
    }

    /// Vagueness is a missing slot, not a tone. The contract names the three
    /// slots, and the shape of the question that fills them: options, a
    /// recommendation, a default, and a stop.
    #[test]
    fn vague_input_is_made_concrete_before_action() {
        for slot in [
            "the object (what file, screen or behavior)",
            "the change (what about it)",
            "the done condition (what proves it)",
        ] {
            assert!(WORKFLOW_GUIDANCE.contains(slot), "missing slot: {slot}");
        }
        assert!(WORKFLOW_GUIDANCE.contains("ask one short question, in the reader's terms"));
        assert!(
            WORKFLOW_GUIDANCE.contains("offers the two or three readings you can see, best first")
        );
        assert!(WORKFLOW_GUIDANCE.contains("says what you will do by default"));
        assert!(WORKFLOW_GUIDANCE.contains("then stop"));
    }

    /// A static prompt rides on every step, so its size is a budget, not a
    /// taste: the framework default stays far below the BSH build's 12 KB cap.
    #[test]
    fn the_framework_prompt_stays_small() {
        assert!(
            DEFAULT_SYSTEM_PROMPT.len() < 6_000,
            "the framework prompt rides on every step: {} bytes",
            DEFAULT_SYSTEM_PROMPT.len()
        );
    }

    #[test]
    fn guidance_names_only_tools_this_crate_owns() {
        for (name, text) in TOOL_GUIDANCE {
            assert!(!text.trim().is_empty(), "{name} guidance is not empty");
            assert_eq!(guidance_for_tool(name), Some(*text));
        }
        assert_eq!(guidance_for_tool("not_a_tool"), None);
    }

    /// Standing guidance names no tool by name: a host's tool set is its own,
    /// and a rule that says `edit_file` stops being true the moment a host
    /// names its editor something else.
    #[test]
    fn the_workflow_rules_do_not_name_a_tool_a_host_may_not_have() {
        for text in [WORKFLOW_GUIDANCE, DEFAULT_SYSTEM_PROMPT] {
            for name in [
                "edit_file",
                "read_file",
                "write_file",
                "update_plan",
                "bash",
                "`",
            ] {
                assert!(
                    !text.contains(name),
                    "the workflow rules stay name-agnostic, found {name}: {text}"
                );
            }
        }
    }

    /// The plan rule names the moment the plan must be current: the final
    /// answer. "As soon as it is done" alone let a model answer first and
    /// leave the last steps pending.
    #[test]
    fn the_plan_guidance_asks_for_the_final_update() {
        assert!(TOOL_PLAN.contains("Mark each item completed as soon as it is done"));
        assert!(TOOL_PLAN.contains("before you give the final answer"));
    }

    /// The bash guidance carries the tool-first rule too: a turn without a
    /// search still reads this paragraph before it reaches for the shell.
    #[test]
    fn the_bash_guidance_prefers_a_tool_over_a_script() {
        assert!(TOOL_BASH.contains("Before you write a script"));
        assert!(TOOL_BASH.contains("the shell is for what no tool covers"));
    }

    /// The discovery paragraph names the one search tool the agent carries and
    /// says the reported tools join the list for a direct call.
    #[test]
    fn the_discovery_guidance_names_the_search_it_uses() {
        assert!(DISCOVERY_GUIDANCE.contains("find_tool"));
        assert!(DISCOVERY_GUIDANCE.contains("Before you script it in bash"));
        assert!(DISCOVERY_GUIDANCE.contains("bash is the fallback"));
        assert!(DISCOVERY_GUIDANCE.contains("joins your tool list"));
        assert!(DISCOVERY_GUIDANCE.contains("directly"));
        assert!(DISCOVERY_GUIDANCE.contains("JSON Schema"));
        assert!(!DISCOVERY_GUIDANCE.trim().is_empty());
    }

    /// The workaround rule has a measured order: the search is the first
    /// move, the shell is the fallback. A prompt that listed them the other
    /// way would license scripting around a tool it never looked for.
    #[test]
    fn discovery_puts_the_search_before_the_shell_fallback() {
        let search = DISCOVERY_GUIDANCE
            .find("call find_tool for any capability you do not see")
            .expect("the tool-first rule");
        let fallback = DISCOVERY_GUIDANCE
            .find("bash is the fallback")
            .expect("the shell fallback rule");
        assert!(
            search < fallback,
            "the search is the first move, the shell the fallback"
        );
    }

    /// The skill paragraph names the pair a searched install actually carries.
    #[test]
    fn the_skill_guidance_names_the_pair_it_uses() {
        assert!(SKILL_DISCOVERY_GUIDANCE.contains("find_skill"));
        assert!(SKILL_DISCOVERY_GUIDANCE.contains("better than improvising"));
        assert!(SKILL_DISCOVERY_GUIDANCE.contains("better than scripting it"));
        assert!(SKILL_DISCOVERY_GUIDANCE.contains("load_skill"));
        assert!(!SKILL_DISCOVERY_GUIDANCE.trim().is_empty());
    }

    /// Discovery is a priority block, not a footnote: it has a heading, both
    /// paragraphs open with a before-you-act rule, and the engine writes them
    /// ahead of the standing contract (see the agentic prompt test).
    #[test]
    fn discovery_opens_with_a_priority_rule() {
        assert!(DISCOVERY_PRIORITY.contains("first"));
        assert!(!DISCOVERY_PRIORITY.trim().is_empty());
        assert!(DISCOVERY_GUIDANCE.starts_with("Your tool list is a subset"));
        assert!(DISCOVERY_GUIDANCE.contains("**Need a tool you do not see? Call find_tool"));
        assert!(SKILL_DISCOVERY_GUIDANCE.starts_with("**Before you start work"));
    }

    /// The prompt must not name a tool the request does not carry.
    #[test]
    fn no_stale_reference_to_a_removed_tool() {
        let corpus = [
            DEFAULT_SYSTEM_PROMPT,
            WORKFLOW_GUIDANCE,
            TOOL_BASH,
            TOOL_JOBS,
            TOOL_PLAN,
            DISCOVERY_PRIORITY,
            DISCOVERY_GUIDANCE,
            SKILL_DISCOVERY_GUIDANCE,
        ];
        let forbidden = [
            "`glob`",
            "`grep`",
            "`todo_write`",
            "`exit_plan_mode`",
            "`ask_user_question`",
            "`web_fetch`",
            "`run_code`",
            "the read tool",
            "the write tool",
            "the edit tool",
        ];
        for text in corpus {
            for needle in forbidden {
                assert!(
                    !text.contains(needle),
                    "stale tool reference {needle} in: {text}"
                );
            }
        }
    }
}
