//! One immutable publication root for Ferris-owned BSH contributions.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use agent::agent::{
    AgentContributionRevision, AgentContributionSnapshot, AgentContributionSnapshotError,
    AgentContributionSource, AgentToolContribution,
};

use super::agent::PreparedBshContributions;
use super::host::{CommandSurface, PanelSurface};

type GenerationMap = BTreeMap<ferris_sdk::GenerationId, Arc<PreparedBshContributions>>;

/// The one published view consumed by Agent and BSH host projections.
pub(crate) struct PublishedContributionSnapshot {
    revision: u64,
    generations: GenerationMap,
    /// Generations whose Agent-facing contributions are currently visible.
    /// Commands and panels intentionally remain visible while a generation is suspended.
    agent_visible: BTreeSet<ferris_sdk::GenerationId>,
    agent: Arc<AgentContributionSnapshot>,
    commands: Arc<[CommandSurface]>,
    panels: Arc<[PanelSurface]>,
    capability_providers: Arc<[Arc<super::capability_provider::FerrisCapabilityProvider>]>,
}

impl PublishedContributionSnapshot {
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn agent(&self) -> &Arc<AgentContributionSnapshot> {
        &self.agent
    }

    pub(crate) fn commands(&self) -> &[CommandSurface] {
        &self.commands
    }

    pub(crate) fn panels(&self) -> &[PanelSurface] {
        &self.panels
    }

    pub(crate) fn capability_providers(
        &self,
    ) -> &[Arc<super::capability_provider::FerrisCapabilityProvider>] {
        &self.capability_providers
    }

    pub(crate) fn capability_provider(
        &self,
        provider: &agent::capability::ProviderId,
    ) -> Option<&Arc<super::capability_provider::FerrisCapabilityProvider>> {
        self.capability_providers
            .iter()
            .find(|candidate| candidate.id() == provider)
    }

    pub(crate) fn capability_catalogue(
        &self,
    ) -> Result<agent::capability::Catalogue, agent::capability::CapabilityError> {
        let mut catalogue = agent::capability::Catalogue::new();
        for provider in self.capability_providers.iter() {
            for descriptor in provider.descriptors() {
                catalogue.insert(descriptor.clone())?;
            }
        }
        Ok(catalogue)
    }

    pub(crate) fn generation_ids(&self) -> impl Iterator<Item = ferris_sdk::GenerationId> + '_ {
        self.generations.keys().copied()
    }

    pub(crate) fn extension_ids(&self) -> BTreeSet<String> {
        self.generations
            .values()
            .map(|candidate| candidate.generation.extension().as_str().to_owned())
            .collect()
    }
}

/// Host-owned publication authority. Readers clone one immutable root while
/// writers serialize compare-and-swap publication under the same lock.
pub(crate) struct PublishedContributionRoot {
    current: RwLock<Arc<PublishedContributionSnapshot>>,
    /// Retired candidates remain owned here until all request pins drain.
    retired: Arc<std::sync::Mutex<Vec<RetiredGeneration>>>,
}

impl Default for PublishedContributionRoot {
    fn default() -> Self {
        Self::new()
    }
}

impl PublishedContributionRoot {
    pub(crate) fn new() -> Self {
        let agent = Arc::new(
            AgentContributionSnapshot::try_new(
                AgentContributionRevision::new(0),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )
            .expect("empty contribution snapshot is valid"),
        );
        Self {
            current: RwLock::new(Arc::new(PublishedContributionSnapshot {
                revision: 0,
                generations: BTreeMap::new(),
                agent_visible: BTreeSet::new(),
                agent,
                commands: Vec::<CommandSurface>::new().into(),
                panels: Vec::<PanelSurface>::new().into(),
                capability_providers: Vec::new().into(),
            })),
            retired: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    pub(crate) fn snapshot(&self) -> Arc<PublishedContributionSnapshot> {
        self.reap_retired();
        Arc::clone(&read(&self.current))
    }

    /// Retain removed generations until their request leases have drained.
    pub(crate) fn retain_retired(&self, retired: Vec<RetiredGeneration>) {
        if retired.is_empty() {
            return;
        }
        let mut pending = self
            .retired
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.extend(retired);
        drop(pending);
        self.reap_retired();
    }

    /// Finalize every retired generation whose last request pin has gone away.
    /// A later request acquisition or publication retries generations that are
    /// still in flight; no extension code is called while the queue is locked.
    pub(crate) fn reap_retired(&self) -> usize {
        Self::reap_retired_queue(&self.retired)
    }

    fn reap_retired_queue(retired: &std::sync::Mutex<Vec<RetiredGeneration>>) -> usize {
        let mut pending = retired
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = pending.len();
        pending.retain(|retired| !retired.finalize_if_drained());
        before - pending.len()
    }

    pub(crate) fn projection(root: &Arc<Self>) -> agent::agent::AgentContributionProjection {
        agent::agent::AgentContributionProjection::new(
            Arc::clone(root) as Arc<dyn AgentContributionSource>
        )
    }

    /// Pin the exact root and every generation it exposes. Publication and
    /// retirement take the write lock, so the root and its admission leases
    /// cannot describe different revisions.
    pub(crate) fn acquire_request(&self) -> Result<ContributionRequestView, PublicationError> {
        self.reap_retired();
        let current = read(&self.current);
        let root = Arc::clone(&current);
        let mut leases = Vec::with_capacity(root.generations.len());
        for candidate in root.generations.values() {
            let lease = candidate
                .generation
                .try_acquire_request()
                .map_err(PublicationError::GenerationAdmission)?;
            leases.push(lease);
        }
        drop(current);
        Ok(ContributionRequestView {
            root,
            leases,
            retired: Arc::clone(&self.retired),
        })
    }

    /// Publish one generation as a single-candidate batch.
    pub(crate) fn publish(
        &self,
        expected_revision: u64,
        candidate: Arc<PreparedBshContributions>,
    ) -> Result<PublicationCommit, PublicationError> {
        self.publish_batch(expected_revision, vec![candidate])
    }

    /// Publish a complete activation batch at one revision and one pointer swap.
    pub(crate) fn publish_batch(
        &self,
        expected_revision: u64,
        candidates: Vec<Arc<PreparedBshContributions>>,
    ) -> Result<PublicationCommit, PublicationError> {
        if candidates.is_empty() {
            return Err(PublicationError::EmptyBatch);
        }

        let mut current = write(&self.current);
        if current.revision != expected_revision {
            return Err(PublicationError::RevisionConflict {
                expected: expected_revision,
                actual: current.revision,
            });
        }

        let mut candidate_ids = BTreeSet::new();
        let mut candidate_extensions = BTreeSet::new();
        for candidate in &candidates {
            let id = candidate.generation_id();
            if !candidate.is_prepared() {
                return Err(PublicationError::CandidateNotPrepared(id));
            }
            if candidate.generation.admission() != ferris_sdk::GenerationAdmission::Open {
                return Err(PublicationError::CandidateAdmissionClosed(id));
            }
            if current.generations.contains_key(&id) || !candidate_ids.insert(id) {
                return Err(PublicationError::GenerationAlreadyPublished(id));
            }
            if !candidate_extensions.insert(candidate.generation.extension().as_str().to_owned()) {
                return Err(PublicationError::DuplicateExtensionInBatch(
                    candidate.generation.extension().as_str().to_owned(),
                ));
            }
        }

        let revision = next_revision(current.revision)?;
        let mut generations = current.generations.clone();
        let mut agent_visible = current.agent_visible.clone();
        let mut retired = Vec::new();
        for candidate in &candidates {
            let replaced_id = generations
                .iter()
                .find(|(_, existing)| {
                    existing.generation.extension() == candidate.generation.extension()
                })
                .map(|(id, _)| *id);
            if let Some(id) = replaced_id
                && let Some(previous) = generations.remove(&id)
            {
                retired.push(previous);
                agent_visible.remove(&id);
            }
            let id = candidate.generation_id();
            generations.insert(id, Arc::clone(candidate));
            agent_visible.insert(id);
        }
        let next = build_snapshot(revision, generations, agent_visible)?;

        let mut reserved = Vec::with_capacity(candidates.len());
        for candidate in &candidates {
            if candidate.reserve_publication() {
                reserved.push(Arc::clone(candidate));
            } else {
                for candidate in reserved {
                    candidate.cancel_publication_reservation();
                }
                return Err(PublicationError::CandidateNotPrepared(
                    candidate.generation_id(),
                ));
            }
        }

        for previous in &retired {
            previous.generation.close_admission();
        }
        let published = Arc::new(next);
        *current = Arc::clone(&published);
        for candidate in &candidates {
            candidate.activate_for_publication();
        }
        drop(current);

        Ok(PublicationCommit {
            snapshot: published,
            retired: retired.into_iter().map(RetiredGeneration::new).collect(),
        })
    }

    /// Atomically replace the entire manager-backed activation set.
    /// Unlike `publish_batch`, generations omitted from `candidates` are
    /// retired. This is the host rebuild boundary for disabled, removed or
    /// preset-excluded extensions.
    pub(crate) fn replace_all_batch(
        &self,
        expected_revision: u64,
        candidates: Vec<Arc<PreparedBshContributions>>,
    ) -> Result<PublicationCommit, PublicationError> {
        let mut current = write(&self.current);
        if current.revision != expected_revision {
            return Err(PublicationError::RevisionConflict {
                expected: expected_revision,
                actual: current.revision,
            });
        }
        if current.generations.is_empty() && candidates.is_empty() {
            return Ok(PublicationCommit {
                snapshot: Arc::clone(&current),
                retired: Vec::new(),
            });
        }

        let mut candidate_ids = BTreeSet::new();
        let mut candidate_extensions = BTreeSet::new();
        let mut generations = BTreeMap::new();
        let mut agent_visible = BTreeSet::new();
        for candidate in &candidates {
            let id = candidate.generation_id();
            if !candidate.is_prepared() {
                return Err(PublicationError::CandidateNotPrepared(id));
            }
            if candidate.generation.admission() != ferris_sdk::GenerationAdmission::Open {
                return Err(PublicationError::CandidateAdmissionClosed(id));
            }
            if current.generations.contains_key(&id) || !candidate_ids.insert(id) {
                return Err(PublicationError::GenerationAlreadyPublished(id));
            }
            if !candidate_extensions.insert(candidate.generation.extension().as_str().to_owned()) {
                return Err(PublicationError::DuplicateExtensionInBatch(
                    candidate.generation.extension().as_str().to_owned(),
                ));
            }
            generations.insert(id, Arc::clone(candidate));
            agent_visible.insert(id);
        }

        let revision = next_revision(current.revision)?;
        let next = build_snapshot(revision, generations, agent_visible)?;
        let mut reserved = Vec::with_capacity(candidates.len());
        for candidate in &candidates {
            if candidate.reserve_publication() {
                reserved.push(Arc::clone(candidate));
            } else {
                for candidate in reserved {
                    candidate.cancel_publication_reservation();
                }
                return Err(PublicationError::CandidateNotPrepared(
                    candidate.generation_id(),
                ));
            }
        }

        let retired: Vec<_> = current.generations.values().cloned().collect();
        for previous in &retired {
            previous.generation.close_admission();
        }
        let published = Arc::new(next);
        *current = Arc::clone(&published);
        for candidate in &candidates {
            candidate.activate_for_publication();
        }
        drop(current);

        Ok(PublicationCommit {
            snapshot: published,
            retired: retired.into_iter().map(RetiredGeneration::new).collect(),
        })
    }

    /// Change only the Agent-facing visibility of one published generation.
    /// Command and panel projections deliberately remain present while suspended.
    /// Existing request views keep their immutable snapshot; new readers observe
    /// the new revision after the single pointer swap.
    pub(crate) fn set_generation_agent_visible(
        &self,
        expected_revision: u64,
        generation_id: ferris_sdk::GenerationId,
        visible: bool,
    ) -> Result<PublicationCommit, PublicationError> {
        let mut current = write(&self.current);
        if current.revision != expected_revision {
            return Err(PublicationError::RevisionConflict {
                expected: expected_revision,
                actual: current.revision,
            });
        }
        if !current.generations.contains_key(&generation_id) {
            return Err(PublicationError::GenerationNotFound(generation_id));
        }
        if current.agent_visible.contains(&generation_id) == visible {
            return Ok(PublicationCommit {
                snapshot: Arc::clone(&current),
                retired: Vec::new(),
            });
        }

        let revision = next_revision(current.revision)?;
        let mut agent_visible = current.agent_visible.clone();
        if visible {
            agent_visible.insert(generation_id);
        } else {
            agent_visible.remove(&generation_id);
        }
        let next = build_snapshot(revision, current.generations.clone(), agent_visible)?;
        let published = Arc::new(next);
        *current = Arc::clone(&published);
        drop(current);

        Ok(PublicationCommit {
            snapshot: published,
            retired: Vec::new(),
        })
    }

    /// Remove one exact generation. A stale generation ID cannot remove its
    /// replacement, even when both share the same ExtensionId.
    pub(crate) fn retire(
        &self,
        expected_revision: u64,
        generation_id: ferris_sdk::GenerationId,
    ) -> Result<PublicationCommit, PublicationError> {
        let mut current = write(&self.current);
        if current.revision != expected_revision {
            return Err(PublicationError::RevisionConflict {
                expected: expected_revision,
                actual: current.revision,
            });
        }
        let mut generations = current.generations.clone();
        let retired = generations
            .remove(&generation_id)
            .ok_or(PublicationError::GenerationNotFound(generation_id))?;
        let revision = next_revision(current.revision)?;
        let mut agent_visible = current.agent_visible.clone();
        agent_visible.remove(&generation_id);
        let next = build_snapshot(revision, generations, agent_visible)?;
        retired.generation.close_admission();
        let published = Arc::new(next);
        *current = Arc::clone(&published);
        drop(current);

        Ok(PublicationCommit {
            snapshot: published,
            retired: vec![RetiredGeneration::new(retired)],
        })
    }
}

impl AgentContributionSource for PublishedContributionRoot {
    fn current_snapshot(&self) -> Arc<AgentContributionSnapshot> {
        Arc::clone(&read(&self.current).agent)
    }

    fn acquire_request_view(
        &self,
    ) -> Result<
        agent::agent::contributions::AgentRequestView,
        agent::agent::contributions::AgentRequestViewError,
    > {
        let request = self.acquire_request().map_err(|error| {
            agent::agent::contributions::AgentRequestViewError::Admission(error.to_string())
        })?;
        let snapshot = Arc::clone(request.agent());
        Ok(agent::agent::contributions::AgentRequestView::new(
            snapshot,
            Arc::new(request),
        ))
    }
}

/// A request pins one root revision and all generations visible in it.
pub(crate) struct ContributionRequestView {
    root: Arc<PublishedContributionSnapshot>,
    leases: Vec<ferris_sdk::GenerationRequestLease>,
    retired: Arc<std::sync::Mutex<Vec<RetiredGeneration>>>,
}

impl Drop for ContributionRequestView {
    fn drop(&mut self) {
        // Drop the request pins before checking the retirement queue. This is
        // the last-owner path for a logical AgentRequestView and makes drained
        // generations eligible immediately, without waiting for another turn.
        self.leases.clear();
        PublishedContributionRoot::reap_retired_queue(&self.retired);
    }
}

impl ContributionRequestView {
    pub(crate) fn revision(&self) -> u64 {
        self.root.revision
    }

    pub(crate) fn agent(&self) -> &Arc<AgentContributionSnapshot> {
        &self.root.agent
    }

    pub(crate) fn commands(&self) -> &[CommandSurface] {
        &self.root.commands
    }

    pub(crate) fn panels(&self) -> &[PanelSurface] {
        &self.root.panels
    }

    pub(crate) fn capability_providers(
        &self,
    ) -> &[Arc<super::capability_provider::FerrisCapabilityProvider>] {
        &self.root.capability_providers
    }

    pub(crate) fn capability_provider(
        &self,
        provider: &agent::capability::ProviderId,
    ) -> Option<&Arc<super::capability_provider::FerrisCapabilityProvider>> {
        self.root.capability_provider(provider)
    }

    pub(crate) fn capability_catalogue(
        &self,
    ) -> Result<agent::capability::Catalogue, agent::capability::CapabilityError> {
        self.root.capability_catalogue()
    }

    /// Resolve one provider from this pinned view and bind it to the exact
    /// generation lease acquired with the view.
    pub(crate) fn pinned_capability_provider(
        &self,
        provider_id: &agent::capability::ProviderId,
    ) -> Option<Arc<dyn agent::capability::CapabilityProvider>> {
        let provider = self.root.capability_provider(provider_id)?;
        let lease = self
            .leases
            .iter()
            .find(|lease| lease.generation_id() == provider.generation_id())?
            .clone();
        Some(Arc::new(
            super::capability_provider::PinnedFerrisCapabilityProvider::new(
                Arc::clone(provider),
                lease,
            ),
        ))
    }

    /// Every provider in this pinned view as a generation-pinned handle.
    pub(crate) fn pinned_capability_providers(
        &self,
    ) -> Vec<Arc<dyn agent::capability::CapabilityProvider>> {
        self.root
            .capability_providers
            .iter()
            .filter_map(|provider| self.pinned_capability_provider(provider.id()))
            .collect()
    }

    pub(crate) fn pinned_generations(&self) -> impl Iterator<Item = ferris_sdk::GenerationId> + '_ {
        self.leases
            .iter()
            .map(ferris_sdk::GenerationRequestLease::generation_id)
    }
}

/// Result of one atomic root publication.
pub(crate) struct PublicationCommit {
    pub(crate) snapshot: Arc<PublishedContributionSnapshot>,
    pub(crate) retired: Vec<RetiredGeneration>,
}

/// A removed generation retained until its already-pinned requests drain.
pub(crate) struct RetiredGeneration {
    candidate: Arc<PreparedBshContributions>,
}

impl RetiredGeneration {
    fn new(candidate: Arc<PreparedBshContributions>) -> Self {
        Self { candidate }
    }

    pub(crate) fn generation_id(&self) -> ferris_sdk::GenerationId {
        self.candidate.generation_id()
    }

    pub(crate) fn is_drained(&self) -> bool {
        self.candidate.generation.is_drained() && self.candidate.calls_drained()
    }

    /// Finalize candidate-owned adapters only after all request pins are gone.
    pub(crate) fn finalize_if_drained(&self) -> bool {
        if !self.is_drained() {
            return false;
        }
        self.candidate.finalize_retired()
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PublicationError {
    #[error("publication revision conflict: expected {expected}, current {actual}")]
    RevisionConflict { expected: u64, actual: u64 },
    #[error("visibility update exceeded {attempts} revision retries")]
    RevisionRetryLimit { attempts: usize },
    #[error("publication revision overflow")]
    RevisionOverflow,
    #[error("an empty candidate batch cannot be published")]
    EmptyBatch,
    #[error("extension {0} appears more than once in one publication batch")]
    DuplicateExtensionInBatch(String),
    #[error("generation {0} is already present in the publication root")]
    GenerationAlreadyPublished(ferris_sdk::GenerationId),
    #[error("candidate generation {0} has already been published or aborted")]
    CandidateNotPrepared(ferris_sdk::GenerationId),
    #[error("candidate generation {0} is not open for admission")]
    CandidateAdmissionClosed(ferris_sdk::GenerationId),
    #[error("generation {0} is not present in the publication root")]
    GenerationNotFound(ferris_sdk::GenerationId),
    #[error("generation request admission failed: {0}")]
    GenerationAdmission(#[source] ferris_sdk::GenerationError),
    #[error(
        "duplicate published contribution name '{name}': {first_kind} conflicts with {second_kind}"
    )]
    DuplicateName {
        name: String,
        first_kind: &'static str,
        second_kind: &'static str,
    },
    #[error("Agent contribution snapshot construction failed: {0}")]
    AgentSnapshot(#[from] AgentContributionSnapshotError),
}

fn build_snapshot(
    revision: u64,
    generations: GenerationMap,
    agent_visible: BTreeSet<ferris_sdk::GenerationId>,
) -> Result<PublishedContributionSnapshot, PublicationError> {
    let mut tools: Vec<AgentToolContribution> = Vec::new();
    let mut prompt_fragments = Vec::new();
    let mut conditional_prompts = Vec::new();
    let mut skills = Vec::new();
    let mut commands = Vec::new();
    let mut panels = Vec::new();
    let mut capability_providers = Vec::new();
    let mut names = Vec::<(String, &'static str)>::new();

    let mut ordered_generations: Vec<_> = generations.values().collect();
    ordered_generations.sort_by(|left, right| {
        left.generation
            .extension()
            .as_str()
            .cmp(right.generation.extension().as_str())
    });
    for candidate in ordered_generations {
        // Reserve public names even while Agent contributions are hidden, so
        // resume cannot introduce a collision that was accepted during suspend.
        names.extend(
            candidate
                .agent
                .tools()
                .iter()
                .map(|tool| (tool.name().to_owned(), "tool")),
        );
        names.extend(candidate.capability_providers.iter().flat_map(|provider| {
            provider
                .descriptors()
                .iter()
                .map(|descriptor| (descriptor.surface.as_str().to_owned(), "capability"))
        }));
        if agent_visible.contains(&candidate.generation_id()) {
            tools.extend(candidate.agent.tools().iter().cloned());
            prompt_fragments.extend(candidate.agent.prompt_fragments().iter().cloned());
            conditional_prompts.extend(candidate.agent.conditional_prompts().iter().cloned());
            skills.extend(candidate.agent.skills().iter().cloned());
            capability_providers.extend(candidate.capability_providers.iter().cloned());
        }
        // Preserve the established suspend contract: commands and panels are
        // host registrations, not Agent execution context.
        commands.extend(candidate.commands.iter().cloned());
        panels.extend(candidate.panels.iter().cloned());
    }
    capability_providers.sort_by(|left, right| left.id().cmp(right.id()));
    names.extend(commands.iter().map(|item| (item.name.clone(), "command")));
    names.extend(panels.iter().map(|item| (item.panel_id.clone(), "panel")));
    names.sort_by(|left, right| left.0.cmp(&right.0));
    for pair in names.windows(2) {
        if pair[0].0 == pair[1].0 {
            return Err(PublicationError::DuplicateName {
                name: pair[0].0.clone(),
                first_kind: pair[0].1,
                second_kind: pair[1].1,
            });
        }
    }

    let agent = Arc::new(AgentContributionSnapshot::try_new(
        AgentContributionRevision::new(revision),
        tools,
        prompt_fragments,
        conditional_prompts,
        skills,
    )?);
    commands.sort_by(|left, right| left.name.cmp(&right.name));
    panels.sort_by(|left, right| left.panel_id.cmp(&right.panel_id));

    Ok(PublishedContributionSnapshot {
        revision,
        generations,
        agent_visible,
        agent,
        commands: commands.into(),
        panels: panels.into(),
        capability_providers: capability_providers.into(),
    })
}

fn next_revision(current: u64) -> Result<u64, PublicationError> {
    current
        .checked_add(1)
        .ok_or(PublicationError::RevisionOverflow)
}

fn read<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
