//! The workspace model tune: `MODEL.md`, and the skill tune that outranks it.

use agent::{Agent, ModelTune};

use crate::model::SkillInvocation;

pub(crate) use agent::agent::tune::{
    WORKSPACE_FILE, ensure_workspace_file, split_frontmatter, workspace_tune,
};

/// The tune this turn's invoked skills declare, later invocation winning.
pub(crate) fn invoked_skill_tune(agent: &Agent, invoked: &[SkillInvocation]) -> Option<ModelTune> {
    let mut tune = ModelTune::default();
    for invocation in invoked {
        let Some(skill) = agent.skill(&invocation.name) else {
            continue;
        };
        if skill.metadata.model.is_empty() {
            continue;
        }
        tune.overlay(&skill.metadata.model);
    }
    (!tune.is_empty()).then_some(tune)
}

/// Apply the invoked skills' tune to this turn's own agent.
pub(crate) fn apply_invoked_skill_tune(agent: &Agent, invoked: &[SkillInvocation]) {
    let Some(tune) = invoked_skill_tune(agent, invoked) else {
        return;
    };
    log::info!(
        "skill model tune applied for this turn: {}",
        invoked
            .iter()
            .map(|invocation| invocation.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    agent.apply_sampling_tune(&tune);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The invoked skill's tune is the last word, and it is applied to the
    /// turn's agent without touching the endpoint it was built with.
    #[test]
    fn an_invoked_skill_tune_reaches_the_turns_agent() {
        let root = tempfile::tempdir().expect("a workspace");
        let dir = root.path().join("alpha");
        std::fs::create_dir_all(&dir).expect("the skill directory");
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: alpha\ndescription: a test skill\nmodel:\n  temperature: 0.0\n  max_tokens: 512\n---\n\nFollow the alpha procedure.\n",
        )
        .expect("the manifest");
        let mut agent = agent::Agent::new(
            agent::AgentConfig {
                temperature: 0.7,
                model: "here/model".to_string(),
                ..agent::AgentConfig::default()
            },
            std::sync::Arc::new(agent::agent::agentic::LlmProvider::new()),
        );
        agent
            .register_skills_from_dir(root.path().to_path_buf())
            .expect("the skill registers");

        let invoked = vec![SkillInvocation {
            name: "alpha".to_string(),
            content: String::new(),
        }];
        let tune = invoked_skill_tune(&agent, &invoked).expect("the skill tunes the model");
        assert_eq!(tune.temperature, Some(0.0));
        assert_eq!(tune.max_tokens, Some(512));

        apply_invoked_skill_tune(&agent, &invoked);
        assert_eq!(agent.sampling().temperature, 0.0, "the skill wins");
        assert_eq!(agent.sampling().max_tokens, Some(512));
        assert_eq!(
            agent.config().model,
            "here/model",
            "the model the agent was built with stays"
        );
    }

    /// A turn that invokes no tuned skill leaves the build's sampling alone.
    #[test]
    fn an_untuned_skill_changes_nothing() {
        let root = tempfile::tempdir().expect("a workspace");
        let dir = root.path().join("beta");
        std::fs::create_dir_all(&dir).expect("the skill directory");
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: beta\ndescription: a plain skill\n---\n\nBody.\n",
        )
        .expect("the manifest");
        let mut agent = agent::Agent::new(
            agent::AgentConfig {
                temperature: 0.7,
                ..agent::AgentConfig::default()
            },
            std::sync::Arc::new(agent::agent::agentic::LlmProvider::new()),
        );
        agent
            .register_skills_from_dir(root.path().to_path_buf())
            .expect("the skill registers");
        let invoked = vec![SkillInvocation {
            name: "beta".to_string(),
            content: String::new(),
        }];
        assert!(invoked_skill_tune(&agent, &invoked).is_none());
        apply_invoked_skill_tune(&agent, &invoked);
        assert_eq!(agent.sampling().temperature, 0.7);
    }
}
