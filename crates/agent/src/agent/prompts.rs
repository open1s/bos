//! The prompt corpus the agent sends, and the rules for composing it.

macro_rules! harness_identity {
    () => {
        "You are an AI agent powered by BOS Harness."
    };
}

macro_rules! default_persona {
    () => {
        "You are a coding agent working directly in the user's workspace, powered by the selected model."
    };
}

/// The harness identity that opens the assembled system prompt.
pub const HARNESS_IDENTITY: &str = harness_identity!();

/// The persona every agent runs with until a workspace or preset names one.
pub const DEFAULT_PERSONA: &str = default_persona!();

/// The standing operating contract every build carries.
macro_rules! workflow_guidance {
    () => {
        concat!(
            "## Resolve\n",
            "Follow the latest user instruction, then workspace instructions and loaded skills. ",
            "Use conversation context for terse requests. Ask one focused question only when ",
            "ambiguity materially changes the outcome or requires authorization. ",
            "Resolve discoverable facts by inspection.\n\n",
            "## Work\n",
            "For repository questions and reviews, inspect relevant code and report evidence. Edit only when requested. ",
            "For requested changes, inspect, make the smallest correct edit, and run the relevant checks. ",
            "Batch independent reads and calls. Explain conceptual questions directly. ",
            "Preserve existing work. Avoid unrelated refactors and unrequested commits or publication. ",
            "If a check fails, investigate and fix what the request covers. ",
            "Distinguish verified facts from assumptions.\n\n",
            "## Report\n",
            "Lead with the outcome, then checks and remaining limitations. ",
            "Use concise language matching the reader. Report unverified work honestly."
        )
    };
}

/// The standing operating contract every build carries.
pub const WORKFLOW_GUIDANCE: &str = workflow_guidance!();

/// The system prompt for the one-shot intent classifier.
pub const INTENT_CLASSIFIER_PROMPT: &str = "You classify one message for a coding agent that works in the user's workspace. Reply with exactly one word: ACTION, EXPLANATION or CONVERSATION.\n\nACTION: the user asks for work in their workspace - fix, implement, change, add, read a file, run, inspect to diagnose, review - or asks a why/what-is-wrong question about their own code. The deliverable may still be an explanation, but producing it needs tools.\nEXPLANATION: the user asks for an explanation, a concept, a comparison or teaching, with no workspace work expected.\nCONVERSATION: a greeting, thanks, small talk, or any message that asks for neither workspace work nor an explanation. A workspace being open is not a request.\n\nNever explain your answer. Reply only ACTION, EXPLANATION or CONVERSATION.";

/// The heading that makes discovery the prompt's FIRST section.
pub const DISCOVERY_PRIORITY: &str = "## Check what you were given first";

/// What the model is told when some tools are withheld from its tool list.
pub const DISCOVERY_GUIDANCE: &str = "Your tool list is a subset. Before scripting in bash, call find_tool for any missing capability. Search with query or regex for names and descriptions. Use name to load the full JSON Schema into your tool list, then call it directly. Use bash when no dedicated tool fits.";

/// What the model is told when skills are searched instead of catalogued.
pub const SKILL_DISCOVERY_GUIDANCE: &str = "Before starting work, use find_skill with query or regex to find relevant skills. Use name for exact metadata, then load_skill to read a matching skill.";

/// The default system prompt: identity, the default persona, then workflow guidance.
pub const DEFAULT_SYSTEM_PROMPT: &str = concat!(
    harness_identity!(),
    "\n\n",
    default_persona!(),
    "\n\n",
    workflow_guidance!()
);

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
pub const TOOL_BASH: &str = "Check `exit_code` in every bash result; a non-zero exit is reported, not failed - investigate before moving on. Before you write a script or one-off command for work a dedicated tool already does, use that tool; the shell is for what no tool covers.";

/// The reference's background-job rule, with BSH's `wait_ms` argument.
pub const TOOL_JOBS: &str = "Track every background job id you start. You are notified in-session when a job finishes — do not busy-poll or sleep on it; keep working on independent steps and never duplicate a running job's work. Before the final answer, collect every still-relevant job with poll_job (pass wait_ms only when genuinely blocked on it), and kill_job jobs that stopped mattering.";

/// The reference's todo guidance, with BSH's `update_plan` tool and item shape.
pub const TOOL_PLAN: &str = "Record and update a task list to plan multi-step work and show progress; skip trivial single-step tasks. Add one item per concrete step before starting. While work remains, keep exactly one item in_progress. Mark each item completed as soon as it is done, and update the whole list before you give the final answer.";

/// The ordered per-tool guidance for the tools this crate owns.
pub const TOOL_GUIDANCE: &[(&str, &str)] = &[
    ("bash", TOOL_BASH),
    ("poll_job", TOOL_JOBS),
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

    #[test]
    fn workflow_covers_evidence_changes_and_verification() {
        for rule in [
            "inspect relevant code",
            "smallest correct edit",
            "relevant checks",
            "Explain conceptual questions directly",
            "Preserve existing work",
            "verified facts from assumptions",
            "unverified work honestly",
        ] {
            assert!(WORKFLOW_GUIDANCE.contains(rule), "{rule}");
        }
    }

    #[test]
    fn workflow_resolves_ambiguity_without_unnecessary_questions() {
        for rule in [
            "latest user instruction",
            "workspace instructions and loaded skills",
            "one focused question",
            "authorization",
            "Resolve discoverable facts by inspection",
        ] {
            assert!(WORKFLOW_GUIDANCE.contains(rule), "{rule}");
        }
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
    fn the_default_prompt_contains_one_workflow() {
        assert_eq!(DEFAULT_SYSTEM_PROMPT.matches(WORKFLOW_GUIDANCE).count(), 1);
        assert_eq!(
            compose_system_prompt("custom")
                .matches(WORKFLOW_GUIDANCE)
                .count(),
            1
        );
    }

    /// A static prompt rides on every step, so its size is a budget, not a
    /// taste: the framework default stays far below the BSH build's 12 KB cap.
    #[test]
    fn the_framework_prompt_stays_small() {
        assert!(
            DEFAULT_SYSTEM_PROMPT.len() < 4_800,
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
        for term in ["find_tool", "query", "regex", "JSON Schema", "directly"] {
            assert!(DISCOVERY_GUIDANCE.contains(term), "{term}");
        }
    }

    #[test]
    fn discovery_puts_the_search_before_the_shell_fallback() {
        let search = DISCOVERY_GUIDANCE
            .find("call find_tool")
            .expect("search first");
        let fallback = DISCOVERY_GUIDANCE
            .find("Use bash when")
            .expect("shell fallback");
        assert!(search < fallback);
    }

    #[test]
    fn the_skill_guidance_names_the_pair_it_uses() {
        for term in ["find_skill", "query", "regex", "load_skill", "matching"] {
            assert!(SKILL_DISCOVERY_GUIDANCE.contains(term), "{term}");
        }
    }

    #[test]
    fn discovery_opens_with_a_priority_rule() {
        assert!(DISCOVERY_PRIORITY.contains("first"));
        assert!(DISCOVERY_GUIDANCE.starts_with("Your tool list is a subset"));
        assert!(SKILL_DISCOVERY_GUIDANCE.starts_with("Before starting work"));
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
