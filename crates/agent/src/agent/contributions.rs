//! Immutable Agent-facing projections of host-published contributions.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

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

static NEXT_REQUEST_VIEW_ID: AtomicU64 = AtomicU64::new(1);

/// Opaque host-owned lease that keeps the generations in one logical
/// request view admitted until the final view clone is dropped.
pub trait AgentRequestLease: Send + Sync {}

impl<T: Send + Sync> AgentRequestLease for T {}

/// A request-scoped immutable snapshot plus its opaque host lifetime lease.
/// Clones share one lease; they do not independently acquire generation pins.
#[derive(Clone)]
pub struct AgentRequestView {
    snapshot: Arc<AgentContributionSnapshot>,
    _lease: Arc<dyn AgentRequestLease>,
    request_id: u64,
    legacy_tools: Option<Arc<crate::tools::ToolRegistry>>,
    legacy_skills: Option<Arc<Vec<SkillContent>>>,
    legacy_prompts: Option<Arc<Vec<String>>>,
    legacy_conditional_prompts: Option<Arc<Vec<ConditionalPrompt>>>,
}

impl AgentRequestView {
    /// Construct a request view after the host has atomically acquired every
    /// generation pin represented by the snapshot.
    #[must_use]
    pub fn new(
        snapshot: Arc<AgentContributionSnapshot>,
        lease: Arc<dyn AgentRequestLease>,
    ) -> Self {
        Self {
            snapshot,
            _lease: lease,
            request_id: NEXT_REQUEST_VIEW_ID.fetch_add(1, Ordering::Relaxed),
            legacy_tools: None,
            legacy_skills: None,
            legacy_prompts: None,
            legacy_conditional_prompts: None,
        }
    }

    pub(crate) fn with_legacy_overlay(
        mut self,
        tools: crate::tools::ToolRegistry,
        skills: Vec<SkillContent>,
        prompts: Vec<String>,
        conditional_prompts: Vec<ConditionalPrompt>,
    ) -> Self {
        self.legacy_tools = Some(Arc::new(tools));
        self.legacy_skills = Some(Arc::new(skills));
        self.legacy_prompts = Some(Arc::new(prompts));
        self.legacy_conditional_prompts = Some(Arc::new(conditional_prompts));
        self
    }

    pub(crate) fn request_id(&self) -> u64 {
        self.request_id
    }

    pub(crate) fn legacy_tools(&self) -> Option<&crate::tools::ToolRegistry> {
        self.legacy_tools.as_deref()
    }

    pub(crate) fn legacy_skills(&self) -> Option<&[SkillContent]> {
        self.legacy_skills
            .as_deref()
            .map(|skills| skills.as_slice())
    }

    pub(crate) fn legacy_prompts(&self) -> Option<&[String]> {
        self.legacy_prompts
            .as_deref()
            .map(|prompts| prompts.as_slice())
    }

    pub(crate) fn legacy_conditional_prompts(&self) -> Option<&[ConditionalPrompt]> {
        self.legacy_conditional_prompts
            .as_deref()
            .map(|prompts| prompts.as_slice())
    }

    /// The immutable contribution snapshot pinned by this logical request.
    #[must_use]
    pub fn snapshot(&self) -> &Arc<AgentContributionSnapshot> {
        &self.snapshot
    }
}

/// Why a host could not acquire a request-pinned contribution view.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum AgentRequestViewError {
    /// The attached source does not implement atomic generation pinning.
    #[error("the contribution source does not support request pinning")]
    RequestPinUnsupported,
    /// The host rejected acquisition because one or more generations no longer admit requests.
    #[error("could not acquire a pinned contribution request view: {0}")]
    Admission(String),
}

/// Host-owned source of the currently published Agent projection.
///
/// Implementations should return a snapshot from the same publication root
/// that owns the corresponding host catalog revision. Request acquisition
/// must atomically pin every generation represented by that snapshot.
pub trait AgentContributionSource: Send + Sync {
    /// Acquire the currently published immutable Agent projection.
    fn current_snapshot(&self) -> Arc<AgentContributionSnapshot>;

    /// Atomically acquire the current snapshot and its generation request pins.
    /// The default fails closed for sources that only support projection reads.
    fn acquire_request_view(&self) -> Result<AgentRequestView, AgentRequestViewError> {
        Err(AgentRequestViewError::RequestPinUnsupported)
    }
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

    /// Acquire one logical request view and its opaque host-owned generation pins.
    pub fn begin_request_view(&self) -> Result<AgentRequestView, AgentRequestViewError> {
        self.source.acquire_request_view()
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
            snapshot
                .tools()
                .iter()
                .map(AgentToolContribution::name)
                .collect::<Vec<_>>(),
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
        let mut agent = crate::agent::Agent::from_config(crate::agent::AgentConfig::default());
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
    fn request_view_clones_share_one_host_lease_until_last_drop() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Lease(Arc<AtomicUsize>);
        impl Drop for Lease {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        struct Source {
            snapshot: Arc<AgentContributionSnapshot>,
            drops: Arc<AtomicUsize>,
        }
        impl AgentContributionSource for Source {
            fn current_snapshot(&self) -> Arc<AgentContributionSnapshot> {
                Arc::clone(&self.snapshot)
            }

            fn acquire_request_view(&self) -> Result<AgentRequestView, AgentRequestViewError> {
                Ok(AgentRequestView::new(
                    Arc::clone(&self.snapshot),
                    Arc::new(Lease(Arc::clone(&self.drops))),
                ))
            }
        }

        let drops = Arc::new(AtomicUsize::new(0));
        let projection = AgentContributionProjection::new(Arc::new(Source {
            snapshot: snapshot(11),
            drops: Arc::clone(&drops),
        }));
        let view = projection.begin_request_view().expect("request view");
        let cloned = view.clone();
        assert_eq!(view.snapshot().revision().get(), 11);
        drop(view);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(cloned);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn request_tool_catalogue_uses_the_frozen_legacy_overlay_and_ferris_snapshot() {
        struct Source(Arc<AgentContributionSnapshot>);
        impl AgentContributionSource for Source {
            fn current_snapshot(&self) -> Arc<AgentContributionSnapshot> {
                Arc::clone(&self.0)
            }

            fn acquire_request_view(&self) -> Result<AgentRequestView, AgentRequestViewError> {
                Ok(AgentRequestView::new(Arc::clone(&self.0), Arc::new(())))
            }
        }

        let mut agent = crate::agent::Agent::from_config(crate::agent::AgentConfig::default());
        agent
            .add_live_async_tool(Arc::new(TestTool {
                name: "legacy_tool",
            }))
            .expect("register legacy tool");
        let snapshot = AgentContributionSnapshot::try_new(
            AgentContributionRevision::new(21),
            vec![tool("ferris_tool")],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .expect("Ferris snapshot");
        agent.set_contribution_projection(AgentContributionProjection::new(Arc::new(Source(
            Arc::new(snapshot),
        ))));
        let view = agent
            .begin_request_view()
            .expect("acquire request view")
            .expect("projection attached");

        let names: Vec<String> = agent
            .all_tools_for_view(&view)
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        assert!(names.iter().any(|name| name == "legacy_tool"));
        assert!(names.iter().any(|name| name == "ferris_tool"));

        agent
            .add_live_async_tool(Arc::new(TestTool { name: "late_tool" }))
            .expect("register after request snapshot");
        let names: Vec<String> = agent
            .all_tools_for_view(&view)
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        assert!(!names.iter().any(|name| name == "late_tool"));
        let model_names: Vec<String> = agent
            .model_tools_for_view(&view)
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        assert!(model_names.iter().any(|name| name == "legacy_tool"));
        assert!(model_names.iter().any(|name| name == "ferris_tool"));
        assert!(!model_names.iter().any(|name| name == "late_tool"));
    }

    #[test]
    fn request_view_source_without_pin_support_fails_closed() {
        struct Source(Arc<AgentContributionSnapshot>);
        impl AgentContributionSource for Source {
            fn current_snapshot(&self) -> Arc<AgentContributionSnapshot> {
                Arc::clone(&self.0)
            }
        }
        let projection = AgentContributionProjection::new(Arc::new(Source(snapshot(12))));
        assert!(matches!(
            projection.begin_request_view(),
            Err(AgentRequestViewError::RequestPinUnsupported)
        ));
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
