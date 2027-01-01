//! The model-facing composition producer.

use capability::composition::{
    CapabilityRequirement, CompositionError, CompositionSpec, LocalScope, RemotePolicy,
    ResolvedComposition,
};
use capability::proposal::{ProposalError, ProposalPolicy, approve, resolve_approved};
use capability::{CapabilityId, Catalogue, NodeId};
use semver::{Version, VersionReq};
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;

/// Why a proposal could not become a plan.
#[derive(Debug, Error)]
pub enum ComposeError {
    /// The JSON does not have the proposal shape.
    #[error("the proposal is not valid JSON: {0}")]
    Json(String),
    /// A top-level or per-requirement field this producer does not accept.
    #[error("the proposal has an unknown field `{0}`")]
    UnknownField(String),
    /// The proposal asks for nothing.
    #[error("the proposal names no requirements")]
    Empty,
    /// A capability id that does not parse.
    #[error("invalid capability id `{value}`: {message}")]
    InvalidId {
        /// What the model wrote.
        value: String,
        /// Why it is not an id.
        message: String,
    },
    /// A capability the catalogue does not offer.
    #[error("unknown capability `{0}`")]
    UnknownCapability(String),
    /// A version range that does not parse.
    #[error("invalid version range `{value}`: {message}")]
    InvalidVersion {
        /// What the model wrote.
        value: String,
        /// Why it is not a range.
        message: String,
    },
    /// A remote policy this producer does not accept.
    #[error("invalid remote policy `{0}` (expected forbidden, allowed, or peer:<node-id>)")]
    InvalidRemote(String),
    /// The host refused the proposal.
    #[error(transparent)]
    Refused(#[from] ProposalError),
    /// The host accepted it but the resolver could not build a plan.
    #[error(transparent)]
    Unresolvable(#[from] CompositionError),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProposal {
    requirements: Vec<RawRequirement>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRequirement {
    capability: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    remote: Option<String>,
}

/// Render the catalogue into the prompt a model answers with a proposal.
pub fn prompt(catalogue: &Catalogue, goal: &str) -> String {
    let mut text =
        String::from("Compose the fewest capabilities that satisfy this goal. Use only the ");
    text.push_str("capability ids listed below; do not invent ids.\n\nGoal: ");
    text.push_str(goal);
    text.push_str("\n\nAvailable capabilities:\n");
    for descriptor in catalogue.iter() {
        let side_effects: Vec<&str> = descriptor
            .side_effects
            .iter()
            .map(|effect| effect.as_str())
            .collect();
        text.push_str(&format!(
            "- {} (version {}, risk {}, side effects: {})\n",
            descriptor.id,
            descriptor.version,
            descriptor.risk.as_str(),
            if side_effects.is_empty() {
                "none".to_string()
            } else {
                side_effects.join(", ")
            }
        ));
    }
    text.push_str(
        "\nReply with JSON only, with no other fields:\n\
{\"requirements\":[{\"capability\":\"<provider>/<name>\",\"version\":\"<semver range>\",\"remote\":\"forbidden\"}]}\n",
    );
    text
}

/// Parse a model proposal into a specification, without validating authority.
pub fn parse(
    value: &Value,
    catalogue: &Catalogue,
    peers: &[capability::composition::PeerCatalogue],
) -> Result<CompositionSpec, ComposeError> {
    let raw: RawProposal = serde_json::from_value(value.clone())
        .map_err(|error| ComposeError::Json(error.to_string()))?;
    if raw.requirements.is_empty() {
        return Err(ComposeError::Empty);
    }

    let mut spec = CompositionSpec::new("compose:model", Version::new(1, 0, 0), "a model proposal");
    for requirement in raw.requirements {
        let id: CapabilityId =
            requirement
                .capability
                .parse()
                .map_err(|error: capability::InvalidId| ComposeError::InvalidId {
                    value: requirement.capability.clone(),
                    message: error.to_string(),
                })?;
        if catalogue.get(&id).is_none()
            && !peers.iter().any(|peer| peer.catalogue.get(&id).is_some())
        {
            return Err(ComposeError::UnknownCapability(requirement.capability));
        }
        let version = match requirement.version {
            Some(text) => {
                VersionReq::parse(&text).map_err(|error| ComposeError::InvalidVersion {
                    value: text.clone(),
                    message: error.to_string(),
                })?
            }
            None => VersionReq::STAR,
        };
        let remote =
            match requirement.remote.as_deref() {
                None | Some("forbidden") => RemotePolicy::Forbidden,
                Some("allowed") => RemotePolicy::Allowed,
                Some(other) => match other.strip_prefix("peer:") {
                    Some(node) => RemotePolicy::Required(NodeId::new(node).map_err(|error| {
                        ComposeError::InvalidRemote(format!("{other}: {error}"))
                    })?),
                    None => return Err(ComposeError::InvalidRemote(other.to_string())),
                },
            };
        spec = spec.with_requirement(CapabilityRequirement::new(id, version).with_remote(remote));
    }
    Ok(spec)
}

/// Parse, approve, and resolve a model proposal.
pub fn compose(
    value: &Value,
    catalogue: &Catalogue,
    peers: &[capability::composition::PeerCatalogue],
    scope: &LocalScope,
    policy: &ProposalPolicy<'_>,
) -> Result<ResolvedComposition, ComposeError> {
    let spec = parse(value, catalogue, peers)?;
    let approved = approve(&spec, catalogue, peers, policy)?;
    Ok(resolve_approved(approved, catalogue, peers, scope)?)
}

/// Resolve a proposal under host policy and optionally record its semantic suitability.
/// The decision is advisory and cannot alter the approved composition.
pub async fn compose_with_decision(
    value: &Value,
    catalogue: &Catalogue,
    peers: &[capability::composition::PeerCatalogue],
    scope: &LocalScope,
    policy: &ProposalPolicy<'_>,
    runtime: Option<std::sync::Arc<react::decision::DecisionRuntime>>,
    goal: &str,
) -> Result<(ResolvedComposition, Option<react::decision::DecisionRun>), ComposeError> {
    let resolved = compose(value, catalogue, peers, scope, policy)?;
    let decision = if let Some(runtime) = runtime {
        let engine: std::sync::Arc<dyn react::decision::DecisionEngine> = runtime;
        let integration = react::decision::DecisionIntegration::shadow(engine);
        integration
            .score_compositions(
                react::decision::Correlation::default(),
                goal,
                vec![react::decision::DecisionCandidate::new(
                    "proposal",
                    value.to_string(),
                )],
            )
            .await
    } else {
        None
    };
    Ok((resolved, decision))
}
