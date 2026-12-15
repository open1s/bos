//! Immutable Agent-facing projections of host-published contributions.

use std::collections::HashSet;
use std::sync::Arc;

use react::tool::registry::AsyncTool;
use thiserror::Error;

use super::ConditionalPrompt;
use crate::skills::SkillContent;

/// Opaque identity of one host-published contribution revision.
///
/// The host supplies this value from its publication authority. The Agent
/// crate deliberately does not depend on Ferris Core or allocate revisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AgentContributionRevision(u64);

impl AgentContributionRevision {
    /// Create a revision identity supplied by the host publication authority.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Return the host-supplied revision value.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// One model-visible tool descriptor paired with its executable adapter.
///
/// The adapter must be created by the host for the same contribution
/// generation as the descriptor. In particular, Ferris adapters are expected
/// to enforce policy and generation-scoped call admission themselves.
#[derive(Clone)]
pub struct AgentToolContribution {
    name: Arc<str>,
    description: Arc<str>,
    schema: Arc<serde_json::Value>,
    dispatch: Arc<dyn AsyncTool>,
}

impl AgentToolContribution {
    /// Capture a stable descriptor from a host-created asynchronous adapter.
    #[must_use]
    pub fn new(dispatch: Arc<dyn AsyncTool>) -> Self {
        let name: Arc<str> = Arc::from(dispatch.name());
        let description: Arc<str> = Arc::from(dispatch.description());
        let schema = Arc::new(dispatch.json_schema());
        Self {
            name,
            description,
            schema,
            dispatch,
        }
    }

    /// The stable public tool name captured with this adapter.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The model-visible description captured with this adapter.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }

    /// The model-visible argument schema captured with this adapter.
    #[must_use]
    pub fn schema(&self) -> &serde_json::Value {
        &self.schema
    }

    /// The host-created adapter paired with this descriptor.
    ///
    /// Ferris integrations must supply a generation-aware adapter here rather
    /// than exposing a raw extension runtime.
    #[must_use]
    pub fn dispatch(&self) -> &Arc<dyn AsyncTool> {
        &self.dispatch
    }
}

/// An immutable Agent-facing projection of one published host revision.
///
/// Construction preserves input order. The host is responsible for validating
/// collisions with base Agent tools and other contribution namespaces before
/// publishing the snapshot.
#[derive(Clone)]
pub struct AgentContributionSnapshot {
    revision: AgentContributionRevision,
    tools: Arc<[AgentToolContribution]>,
    prompt_fragments: Arc<[String]>,
    conditional_prompts: Arc<[ConditionalPrompt]>,
    skills: Arc<[SkillContent]>,
}

impl AgentContributionSnapshot {
    /// Build a snapshot from one already-validated host publication candidate.
    ///
    /// Duplicate names within the contributed tool set are rejected before
    /// the snapshot can be published.
    pub fn try_new(
        revision: AgentContributionRevision,
        tools: Vec<AgentToolContribution>,
        prompt_fragments: Vec<String>,
        conditional_prompts: Vec<ConditionalPrompt>,
        skills: Vec<SkillContent>,
    ) -> Result<Self, AgentContributionSnapshotError> {
        let mut names = HashSet::with_capacity(tools.len());
        for tool in &tools {
            if tool.name().trim().is_empty() {
                return Err(AgentContributionSnapshotError::EmptyToolName);
            }
            if !names.insert(tool.name().to_owned()) {
                return Err(AgentContributionSnapshotError::DuplicateToolName(
                    tool.name().to_owned(),
                ));
            }
        }

        Ok(Self {
            revision,
            tools: tools.into(),
            prompt_fragments: prompt_fragments.into(),
            conditional_prompts: conditional_prompts.into(),
            skills: skills.into(),
        })
    }

    /// The revision assigned by the host publication authority.
    #[must_use]
    pub const fn revision(&self) -> AgentContributionRevision {
        self.revision
    }

    /// Tool descriptors and their paired dispatch adapters, in publication order.
    #[must_use]
    pub fn tools(&self) -> &[AgentToolContribution] {
        &self.tools
    }

    /// Unconditional prompt fragments, in publication order.
    #[must_use]
    pub fn prompt_fragments(&self) -> &[String] {
        &self.prompt_fragments
    }

    /// Conditional prompt contributions, in publication order.
    #[must_use]
    pub fn conditional_prompts(&self) -> &[ConditionalPrompt] {
        &self.conditional_prompts
    }

    /// Skills carried by this revision, in publication order.
    #[must_use]
    pub fn skills(&self) -> &[SkillContent] {
        &self.skills
    }
}

/// Errors detected while constructing an unpublished contribution snapshot.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum AgentContributionSnapshotError {
    /// A contributed tool has no usable public name.
    #[error("contributed tool name must not be empty")]
    EmptyToolName,
    /// Two contributions in one snapshot use the same public tool name.
    #[error("duplicate contributed tool name: {0}")]
    DuplicateToolName(String),
}

/// Host-owned source of the currently published Agent projection.
///
/// Implementations should return a snapshot from the same publication root
/// that owns the corresponding host catalog revision. This method must not
/// invoke extension code or perform asynchronous work.
pub trait AgentContributionSource: Send + Sync {
    /// Acquire the currently published immutable Agent projection.
    fn current_snapshot(&self) -> Arc<AgentContributionSnapshot>;
}

/// Read-only handle to a host-owned contribution publication authority.
///
/// Clones share the same source; this handle does not own a separate snapshot
/// pointer and cannot publish or mutate contributions.
#[derive(Clone)]
pub struct AgentContributionProjection {
    source: Arc<dyn AgentContributionSource>,
}

impl AgentContributionProjection {
    /// Create a projection over a host-owned publication source.
    #[must_use]
    pub fn new(source: Arc<dyn AgentContributionSource>) -> Self {
        Self { source }
    }

    /// Read the current immutable snapshot from the host publication source.
    #[must_use]
    pub fn current_snapshot(&self) -> Arc<AgentContributionSnapshot> {
        self.source.current_snapshot()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use react::tool::ToolError;
    use serde_json::{Value, json};
    use std::sync::RwLock;

    struct TestTool {
        name: &'static str,
    }

    #[async_trait]
    impl AsyncTool for TestTool {
        fn name(&self) -> &str {
            self.name
        }

        fn description(&self) -> String {
            format!("description for {}", self.name)
        }

        async fn run(&self, _input: &Value) -> Result<Value, ToolError> {
            Ok(Value::Null)
        }

        fn json_schema(&self) -> Value {
            json!({"type": "object", "title": self.name})
        }
    }

    fn tool(name: &'static str) -> AgentToolContribution {
        AgentToolContribution::new(Arc::new(TestTool { name }))
    }

    fn snapshot(revision: u64) -> Arc<AgentContributionSnapshot> {
        Arc::new(
            AgentContributionSnapshot::try_new(
                AgentContributionRevision::new(revision),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )
            .expect("valid empty snapshot"),
        )
    }

    #[test]
    fn snapshot_preserves_tool_order_and_descriptor_dispatch_pairing() {
        let snapshot = AgentContributionSnapshot::try_new(
            AgentContributionRevision::new(7),
            vec![tool("first"), tool("second")],
            vec!["prompt-a".into(), "prompt-b".into()],
            Vec::new(),
            Vec::new(),
        )
        .expect("snapshot");

        assert_eq!(snapshot.revision().get(), 7);
        assert_eq!(
            snapshot.tools().iter().map(AgentToolContribution::name).collect::<Vec<_>>(),
            vec!["first", "second"]
        );
        assert_eq!(snapshot.tools()[0].description(), "description for first");
        assert_eq!(snapshot.tools()[0].schema()["title"], "first");
        assert_eq!(snapshot.tools()[0].dispatch().name(), "first");
        assert_eq!(
            snapshot
                .prompt_fragments()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["prompt-a", "prompt-b"]
        );
    }

    #[test]
    fn duplicate_tool_names_are_rejected_before_publication() {
        let error = AgentContributionSnapshot::try_new(
            AgentContributionRevision::new(1),
            vec![tool("duplicate"), tool("duplicate")],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        let error = match error {
            Err(error) => error,
            Ok(_) => panic!("duplicate names must fail"),
        };

        assert_eq!(
            error,
            AgentContributionSnapshotError::DuplicateToolName("duplicate".into())
        );
    }

    #[test]
    fn projection_clones_share_host_publication_visibility() {
        struct Source(RwLock<Arc<AgentContributionSnapshot>>);

        impl AgentContributionSource for Source {
            fn current_snapshot(&self) -> Arc<AgentContributionSnapshot> {
                Arc::clone(&self.0.read().expect("source lock"))
            }
        }

        let source = Arc::new(Source(RwLock::new(snapshot(1))));
        let projection = AgentContributionProjection::new(source.clone());
        let cloned = projection.clone();

        *source.0.write().expect("source lock") = snapshot(2);

        assert_eq!(projection.current_snapshot().revision().get(), 2);
        assert_eq!(cloned.current_snapshot().revision().get(), 2);
        assert!(Arc::ptr_eq(
            &projection.current_snapshot(),
            &cloned.current_snapshot()
        ));
    }

    #[test]
    fn cloned_agents_share_the_host_contribution_projection() {
        struct Source(RwLock<Arc<AgentContributionSnapshot>>);

        impl AgentContributionSource for Source {
            fn current_snapshot(&self) -> Arc<AgentContributionSnapshot> {
                Arc::clone(&self.0.read().expect("source lock"))
            }
        }

        let source = Arc::new(Source(RwLock::new(snapshot(3))));
        let projection = AgentContributionProjection::new(source.clone());
        let mut agent = crate::agent::agent::Agent::from_config(
            crate::agent::agent::AgentConfig::default(),
        );
        agent.set_contribution_projection(projection);
        let cloned = agent.clone();

        *source.0.write().expect("source lock") = snapshot(4);

        let original_view = agent
            .contribution_projection()
            .expect("original projection")
            .current_snapshot();
        let cloned_view = cloned
            .contribution_projection()
            .expect("cloned projection")
            .current_snapshot();

        assert_eq!(original_view.revision().get(), 4);
        assert_eq!(cloned_view.revision().get(), 4);
        assert!(Arc::ptr_eq(&original_view, &cloned_view));
    }

    #[test]
    fn empty_tool_names_are_rejected() {
        let result = AgentContributionSnapshot::try_new(
            AgentContributionRevision::new(1),
            vec![tool("")],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("empty names must fail"),
        };

        assert_eq!(error, AgentContributionSnapshotError::EmptyToolName);
    }
}
