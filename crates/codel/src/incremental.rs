//! Incremental re-indexing: per-file change detection and graph merge.
//!
//! A full build parses every source in the workspace and republishes the whole
//! graph. That is the right cost for a first build, and the wrong cost for the
//! one-file edit an editor produces between two tool calls. This module carries
//! the two pieces an incremental refresh needs, and nothing that reads source:
//!
//! * a per-file manifest - path, metadata fingerprint, and the reference and
//!   relation counters that file contributed - persisted beside the graph, so a
//!   scan names the files that moved instead of re-reading the tree;
//! * [`merge_snapshot`], which replaces exactly the affected region of a stored
//!   graph with the graph a subset build produced, and re-points the unchanged
//!   edges that pointed at declarations whose identity moved inside a changed
//!   file.
//!
//! The merge is deliberately conservative about what it cannot know. An edge
//! from an unchanged file to a declaration inside a changed file is re-attached
//! only when exactly one declaration in the changed files carries that name and
//! kind; otherwise it is dropped and counted, because a guess would be worse
//! than a gap the response reports.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::fs::WorkspaceEntryKind;
use crate::graph::{
    EdgeKind, EvidenceClass, GraphCoverage, GraphEdge, GraphError, GraphNode, GraphSnapshot,
    NodeId, NodeKind, ReferenceEvidence,
};
use crate::index::SourceIndexReport;
use crate::resolution::{SymbolCandidateReport, SymbolId, SymbolRecord};
use crate::scanner::WorkspaceScanReport;
use crate::workspace::WorkspaceId;

/// Store metadata key holding the per-file manifest of a generation.
///
/// The graph store's metadata is a string map, so the manifest travels with the
/// graph it describes and is read back by the same load that reads the graph.
pub const FILE_MANIFEST_KEY: &str = "codel.fileManifest";

/// Schema version of the persisted per-file manifest.
const FILE_MANIFEST_VERSION: u32 = 1;

/// Most files one incremental pass replaces.
///
/// Above this the subset build stops paying for itself: the merge is linear in
/// the graph, so a change that large is cheaper to answer with a full build.
pub const MAX_INCREMENTAL_FILES: usize = 256;

/// What one file contributed to the graph, beside its fingerprint.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct FileStat {
    /// Reference records extracted from the file.
    pub references: u64,
    /// References whose name matched no declaration.
    pub unresolved_references: u64,
    /// References outside the supported syntactic subset.
    pub unsupported_references: u64,
    /// Relationship facts extracted from the file.
    pub relations: u64,
    /// Relationship facts without a source or target candidate.
    pub unresolved_relations: u64,
}

impl FileStat {
    fn add(&mut self, other: &Self) {
        self.references = self.references.saturating_add(other.references);
        self.unresolved_references = self
            .unresolved_references
            .saturating_add(other.unresolved_references);
        self.unsupported_references = self
            .unsupported_references
            .saturating_add(other.unsupported_references);
        self.relations = self.relations.saturating_add(other.relations);
        self.unresolved_relations = self
            .unresolved_relations
            .saturating_add(other.unresolved_relations);
    }
}

/// One file's entry in the persisted manifest.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FileRecord {
    /// Metadata fingerprint: size and modification time of the scanned file.
    pub fingerprint: String,
    /// Counters this file contributed to the graph it belongs to.
    #[serde(flatten)]
    pub stat: FileStat,
}

/// Per-file manifest persisted with one graph generation.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct FileManifest {
    /// Manifest schema version.
    pub version: u32,
    /// One entry per scanned file, keyed by workspace-relative path.
    pub files: BTreeMap<String, FileRecord>,
}

impl FileManifest {
    /// Encode the manifest for the graph store's metadata map.
    ///
    /// # Errors
    ///
    /// Returns the serializer's message when the manifest cannot be encoded.
    pub fn to_metadata(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|error| format!("file manifest encode failed: {error}"))
    }

    /// Decode a manifest written by [`Self::to_metadata`].
    ///
    /// Returns `None` for a generation that carries no readable manifest of a
    /// known version: the caller then rebuilds instead of guessing which files
    /// changed.
    #[must_use]
    pub fn from_metadata(text: &str) -> Option<Self> {
        let manifest: Self = serde_json::from_str(text).ok()?;
        (manifest.version == FILE_MANIFEST_VERSION).then_some(manifest)
    }

    /// One file's record.
    #[must_use]
    pub fn get(&self, path: &Path) -> Option<&FileRecord> {
        self.files.get(path.to_string_lossy().as_ref())
    }

    /// Counters carried by the manifest for one path.
    #[must_use]
    pub fn stat(&self, path: &Path) -> Option<FileStat> {
        self.get(path).map(|record| record.stat)
    }
}

/// Source fingerprint of one scanned file.
///
/// The size and modification time the walk already stat'ed are the change a
/// rebuild reacts to; a rewrite that preserves both is the one edit this misses,
/// and an editor has to arrange that on purpose.
#[must_use]
pub fn fingerprint_entry(entry: &crate::fs::WorkspaceEntry) -> String {
    let nanos = entry
        .modified
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|since| since.as_nanos())
        .unwrap_or(0);
    format!("{}:{}", entry.size_bytes.unwrap_or(0), nanos)
}

/// Fingerprints of every file one scan accepted.
#[must_use]
pub fn scan_fingerprints(scan: &WorkspaceScanReport) -> BTreeMap<String, String> {
    scan.entries
        .iter()
        .filter(|entry| entry.kind == WorkspaceEntryKind::File)
        .map(|entry| {
            (
                entry.relative_path.to_string_lossy().into_owned(),
                fingerprint_entry(entry),
            )
        })
        .collect()
}

/// Files a scan reports as added, changed or deleted against a manifest.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FileDelta {
    /// Paths the manifest does not know.
    pub added: Vec<PathBuf>,
    /// Paths whose fingerprint moved.
    pub changed: Vec<PathBuf>,
    /// Paths the manifest knows and the scan no longer sees.
    pub deleted: Vec<PathBuf>,
}

impl FileDelta {
    /// Files whose region of the graph must be rebuilt.
    #[must_use]
    pub fn affected(&self) -> BTreeSet<PathBuf> {
        self.added
            .iter()
            .chain(self.changed.iter())
            .chain(self.deleted.iter())
            .cloned()
            .collect()
    }

    /// Every file this delta touches, in one count.
    #[must_use]
    pub fn count(&self) -> usize {
        self.added.len() + self.changed.len() + self.deleted.len()
    }

    /// Whether nothing moved, so the stored generation is still current.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count() == 0
    }
}

/// Compare a stored manifest with the fingerprints of a fresh scan.
#[must_use]
pub fn compute_delta(stored: &FileManifest, current: &BTreeMap<String, String>) -> FileDelta {
    let mut delta = FileDelta::default();
    for (path, fingerprint) in current {
        match stored.files.get(path) {
            Some(record) if record.fingerprint == *fingerprint => {}
            Some(_) => delta.changed.push(PathBuf::from(path)),
            None => delta.added.push(PathBuf::from(path)),
        }
    }
    for path in stored.files.keys() {
        if !current.contains_key(path) {
            delta.deleted.push(PathBuf::from(path));
        }
    }
    delta
}

/// Whether a delta is worth an incremental pass.
///
/// A pass replaces a region of the graph, so it must be clearly smaller than the
/// workspace it patches: a change covering a large share of the files costs more
/// in merge bookkeeping than a build that starts over.
#[must_use]
pub fn is_incremental_candidate(delta: &FileDelta, total_files: usize) -> bool {
    let affected = delta.count();
    affected > 0 && affected <= MAX_INCREMENTAL_FILES && affected * 2 < total_files
}

/// Per-file reference and relation counters for the files one pass parsed.
///
/// Reference counters come from the candidate catalog grouped by the path the
/// reference was read from. Relation counters are resolved the way graph
/// assembly resolves them - the source must be declared in the relation's own
/// file, the target must be declared somewhere in the catalog - so the numbers
/// this pass adds are the ones a full build would have counted.
#[must_use]
pub fn file_statistics(
    report: &SourceIndexReport,
    candidates: &SymbolCandidateReport,
) -> BTreeMap<String, FileStat> {
    let mut stats: BTreeMap<String, FileStat> = BTreeMap::new();
    // A file that parsed must be represented even when it contributed nothing,
    // so a stale counter from the previous generation is cleared rather than
    // carried forward.
    for file in &report.files {
        stats
            .entry(file.path.to_string_lossy().into_owned())
            .or_default();
    }
    for reference in &candidates.references {
        let entry = stats
            .entry(reference.path.to_string_lossy().into_owned())
            .or_default();
        entry.references = entry.references.saturating_add(1);
        match reference.state {
            crate::resolution::CandidateState::NoCandidates => {
                entry.unresolved_references = entry.unresolved_references.saturating_add(1);
            }
            crate::resolution::CandidateState::UnsupportedSyntax => {
                entry.unsupported_references = entry.unsupported_references.saturating_add(1);
            }
            crate::resolution::CandidateState::UniqueCandidate
            | crate::resolution::CandidateState::AmbiguousCandidates => {}
        }
    }
    let mut targets_by_name: BTreeMap<&str, usize> = BTreeMap::new();
    let mut declared: BTreeSet<(&Path, &str)> = BTreeSet::new();
    for symbol in &candidates.symbols {
        *targets_by_name.entry(symbol.name.as_str()).or_default() += 1;
        declared.insert((symbol.id.path.as_path(), symbol.name.as_str()));
    }
    for file in &report.files {
        let Some(parse) = &file.parse else {
            continue;
        };
        let entry = stats
            .entry(file.path.to_string_lossy().into_owned())
            .or_default();
        for relation in &parse.relations {
            entry.relations = entry.relations.saturating_add(1);
            let source = declared.contains(&(file.path.as_path(), relation.source_name.as_str()));
            let target = targets_by_name
                .get(relation.target_name.as_str())
                .copied()
                .unwrap_or(0);
            if !source || target == 0 {
                entry.unresolved_relations = entry.unresolved_relations.saturating_add(1);
            }
        }
    }
    stats
}

/// Manifest for one index pass: current fingerprints for every scanned file,
/// this pass's counters for the files it parsed, and the previous generation's
/// counters for everything it did not touch.
#[must_use]
pub fn manifest_for_pass(
    scan: &WorkspaceScanReport,
    stats: &BTreeMap<String, FileStat>,
    carry: Option<&FileManifest>,
) -> FileManifest {
    let mut files = BTreeMap::new();
    for entry in scan
        .entries
        .iter()
        .filter(|entry| entry.kind == WorkspaceEntryKind::File)
    {
        let path = entry.relative_path.to_string_lossy().into_owned();
        let stat = stats
            .get(&path)
            .copied()
            .or_else(|| carry.and_then(|manifest| manifest.stat(&entry.relative_path)));
        files.insert(
            path,
            FileRecord {
                fingerprint: fingerprint_entry(entry),
                stat: stat.unwrap_or_default(),
            },
        );
    }
    FileManifest {
        version: FILE_MANIFEST_VERSION,
        files,
    }
}

/// Coverage counters a merge carries instead of recomputing.
///
/// Node, file, edge and evidence counts follow from the merged graph and are
/// recomputed there. Reference and relation counts were counted while parsing
/// and cannot be recovered from a graph, so a merge folds the replaced files'
/// old counters out and the new pass's counters in.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CarriedCoverage {
    /// Reference records considered.
    pub references: usize,
    /// References with no same-name declaration.
    pub unresolved_references: u64,
    /// References outside the supported syntactic subset.
    pub unsupported_references: u64,
    /// Relationship facts considered.
    pub relations: usize,
    /// Relationship facts without a source or target candidate.
    pub unresolved_relations: u64,
}

/// Fold the counters of the files a pass replaced into the stored generation's.
#[must_use]
pub fn carried_coverage(
    base: GraphCoverage,
    stored: &FileManifest,
    replaced: &BTreeMap<String, FileStat>,
    affected: &BTreeSet<PathBuf>,
) -> CarriedCoverage {
    let mut carried = CarriedCoverage {
        references: base.references,
        unresolved_references: base.unresolved_references,
        unsupported_references: base.unsupported_references,
        relations: base.relations,
        unresolved_relations: base.unresolved_relations,
    };
    let mut fresh: FileStat = FileStat::default();
    for path in affected {
        let key = path.to_string_lossy().into_owned();
        if let Some(old) = stored.files.get(&key) {
            carried.references = carried
                .references
                .saturating_sub(usize::try_from(old.stat.references).unwrap_or(usize::MAX));
            carried.unresolved_references = carried
                .unresolved_references
                .saturating_sub(old.stat.unresolved_references);
            carried.unsupported_references = carried
                .unsupported_references
                .saturating_sub(old.stat.unsupported_references);
            carried.relations = carried
                .relations
                .saturating_sub(usize::try_from(old.stat.relations).unwrap_or(usize::MAX));
            carried.unresolved_relations = carried
                .unresolved_relations
                .saturating_sub(old.stat.unresolved_relations);
        }
        if let Some(stat) = replaced.get(&key) {
            fresh.add(stat);
        }
    }
    carried.references = carried
        .references
        .saturating_add(usize::try_from(fresh.references).unwrap_or(usize::MAX));
    carried.unresolved_references = carried
        .unresolved_references
        .saturating_add(fresh.unresolved_references);
    carried.unsupported_references = carried
        .unsupported_references
        .saturating_add(fresh.unsupported_references);
    carried.relations = carried
        .relations
        .saturating_add(usize::try_from(fresh.relations).unwrap_or(usize::MAX));
    carried.unresolved_relations = carried
        .unresolved_relations
        .saturating_add(fresh.unresolved_relations);
    carried
}

/// What a merge had to do about the edges it could not keep verbatim.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct MergeStats {
    /// Edges carried over from the stored generation.
    pub kept_edges: u64,
    /// Edges replaced by the pass's own build.
    pub fresh_edges: u64,
    /// Unchanged edges re-attached to the re-declared target in a changed file.
    pub repaired_edges: u64,
    /// Unchanged edges whose target no longer carries a single matching
    /// declaration; they are dropped rather than guessed.
    pub dropped_edges: u64,
}

/// Declarations a stored generation already holds outside the affected paths.
///
/// A subset build resolves names against the whole workspace, not only against
/// the files it parsed, so the catalog is completed from the graph the previous
/// generation produced. Identities round-trip exactly: a declaration node's
/// path, range and kind are what [`NodeId::symbol`] is computed from.
#[must_use]
pub fn catalog_from_snapshot(
    snapshot: &GraphSnapshot,
    workspace_id: WorkspaceId,
    affected: &BTreeSet<PathBuf>,
) -> Vec<SymbolRecord> {
    snapshot
        .nodes
        .iter()
        .filter(|node| node.kind.is_symbol() && !affected.contains(&node.path))
        .filter_map(|node| {
            let NodeKind::Symbol(kind) = node.kind else {
                return None;
            };
            let range = node.range?;
            Some(SymbolRecord {
                id: SymbolId {
                    workspace_id,
                    path: node.path.clone(),
                    start_byte: range.start_byte,
                    end_byte: range.end_byte,
                    kind,
                },
                name: node.name.clone(),
            })
        })
        .collect()
}

/// One subset build's catalog, completed with the workspace's other
/// declarations so name resolution stays workspace-wide.
#[must_use]
pub fn extend_catalog(
    report: &SymbolCandidateReport,
    mut extra: Vec<SymbolRecord>,
) -> SymbolCandidateReport {
    let known: BTreeSet<NodeId> = report
        .symbols
        .iter()
        .map(|symbol| NodeId::symbol(&symbol.id))
        .collect();
    extra.retain(|symbol| !known.contains(&NodeId::symbol(&symbol.id)));
    let mut symbols = report.symbols.clone();
    symbols.extend(extra);
    symbols.sort_by(|left, right| {
        left.id
            .path
            .cmp(&right.id.path)
            .then_with(|| left.id.start_byte.cmp(&right.id.start_byte))
            .then_with(|| left.id.end_byte.cmp(&right.id.end_byte))
            .then_with(|| left.id.kind.cmp(&right.id.kind))
    });
    SymbolCandidateReport {
        workspace_id: report.workspace_id,
        symbols,
        references: report.references.clone(),
        unique_candidate_references: report.unique_candidate_references,
        ambiguous_references: report.ambiguous_references,
        unresolved_references: report.unresolved_references,
        unsupported_references: report.unsupported_references,
    }
}

/// Replace the affected region of a stored graph with a subset build.
///
/// Nodes and edges owned by an affected path are dropped, the subset build's
/// nodes and edges for those paths are added, and an unchanged edge that pointed
/// at a declaration inside an affected path is re-attached when exactly one
/// declaration in the subset build carries that name and kind.
///
/// # Errors
///
/// Returns [`GraphError::MixedWorkspaces`] when the two snapshots describe
/// different workspaces, and whatever graph validation reports when the merged
/// node set is not a consistent graph.
pub fn merge_snapshot(
    base: &GraphSnapshot,
    fresh: &GraphSnapshot,
    affected: &BTreeSet<PathBuf>,
    carried: CarriedCoverage,
) -> Result<(GraphSnapshot, MergeStats), GraphError> {
    if base.workspace_id != fresh.workspace_id {
        return Err(GraphError::MixedWorkspaces);
    }
    let mut stats = MergeStats::default();
    let mut nodes: BTreeMap<NodeId, GraphNode> = BTreeMap::new();
    // Lookups borrow the base generation: a patch of one file in a workspace of
    // a few hundred thousand declarations must not clone every node id and path
    // just to find out which region an edge belongs to.
    let mut base_paths: BTreeMap<&NodeId, &Path> = BTreeMap::new();
    for node in &base.nodes {
        base_paths.insert(&node.id, node.path.as_path());
        if !affected.contains(&node.path) {
            nodes.insert(node.id.clone(), node.clone());
        }
    }
    let mut fresh_nodes: BTreeMap<&str, Vec<&GraphNode>> = BTreeMap::new();
    for node in &fresh.nodes {
        if !affected.contains(&node.path) {
            continue;
        }
        fresh_nodes
            .entry(node.name.as_str())
            .or_default()
            .push(node);
        nodes.insert(node.id.clone(), node.clone());
    }

    // The kept edges are the whole base generation - a few hundred thousand of
    // them - and they already arrive in key order, so they are collected as
    // they are and only the handful a patch adds is looked up by bisection.
    // Routing all of them through an ordered map cloned two node ids per edge
    // and allocated a map node per edge for an order they already had.
    let mut edges: Vec<GraphEdge> = Vec::with_capacity(base.edges.len());
    let mut repair: Vec<&GraphEdge> = Vec::new();
    for edge in &base.edges {
        let from_affected = base_paths
            .get(&edge.from)
            .is_some_and(|path| affected.contains(*path));
        let to_affected = base_paths
            .get(&edge.to)
            .is_some_and(|path| affected.contains(*path));
        if from_affected {
            // The pass's own build replaced every edge this file emits.
            continue;
        }
        if !to_affected {
            edges.push(edge.clone());
            stats.kept_edges += 1;
            continue;
        }
        repair.push(edge);
    }
    // A snapshot is in key order in practice; the sort is what makes the
    // bisection below sound for one that is not, and it costs a pass over an
    // already sorted vector. The dedup keeps one edge per key, which is what
    // the ordered map did before it.
    edges.sort_by(edge_order);
    edges.dedup_by(|next, kept| {
        next.from == kept.from && next.to == kept.to && next.kind == kept.kind
    });
    // The edges the patch adds: deduplicated against the kept ones by
    // bisection, and against each other in a map small enough to be irrelevant.
    let mut added: BTreeMap<(NodeId, NodeId, EdgeKind), GraphEdge> = BTreeMap::new();
    for edge in &fresh.edges {
        if !nodes.contains_key(&edge.from) || !nodes.contains_key(&edge.to) {
            continue;
        }
        let key = (edge.from.clone(), edge.to.clone(), edge.kind);
        if let Ok(index) = edges.binary_search_by(|candidate| edge_key_order(candidate, &key)) {
            let existing = &mut edges[index];
            existing.class = existing.class.max(edge.class);
            let mut references = existing.references.clone();
            references.extend(edge.references.iter().cloned());
            references.sort_by(reference_order);
            references.dedup();
            existing.references = references;
            continue;
        }
        match added.entry(key) {
            Entry::Occupied(mut slot) => {
                let existing = slot.get_mut();
                existing.class = existing.class.max(edge.class);
                let mut references = existing.references.clone();
                references.extend(edge.references.iter().cloned());
                references.sort_by(reference_order);
                references.dedup();
                existing.references = references;
            }
            Entry::Vacant(slot) => {
                slot.insert(edge.clone());
                stats.fresh_edges += 1;
            }
        }
    }

    let base_nodes: BTreeMap<&NodeId, &GraphNode> =
        base.nodes.iter().map(|node| (&node.id, node)).collect();
    for edge in repair {
        let Some(target) = base_nodes.get(&edge.to) else {
            stats.dropped_edges += 1;
            continue;
        };
        let candidates: Vec<&GraphNode> = fresh_nodes
            .get(target.name.as_str())
            .map(|nodes| {
                nodes
                    .iter()
                    .copied()
                    .filter(|node| node.kind == target.kind)
                    .collect()
            })
            .unwrap_or_default();
        let [replacement] = candidates.as_slice() else {
            stats.dropped_edges += 1;
            continue;
        };
        let key = (edge.from.clone(), replacement.id.clone(), edge.kind);
        if edges
            .binary_search_by(|candidate| edge_key_order(candidate, &key))
            .is_ok()
            || added.contains_key(&key)
        {
            stats.dropped_edges += 1;
            continue;
        }
        added.insert(
            key,
            GraphEdge {
                from: edge.from.clone(),
                to: replacement.id.clone(),
                kind: edge.kind,
                class: edge.class.max(EvidenceClass::Inferred),
                references: edge.references.clone(),
            },
        );
        stats.repaired_edges += 1;
    }

    edges.extend(added.into_values());
    edges.sort_by(edge_order);
    let mut coverage = GraphCoverage {
        references: carried.references,
        relations: carried.relations,
        unresolved_references: carried.unresolved_references,
        unsupported_references: carried.unsupported_references,
        unresolved_relations: carried.unresolved_relations,
        ..GraphCoverage::default()
    };
    for node in nodes.values() {
        if node.kind.is_symbol() {
            coverage.symbols += 1;
        } else {
            coverage.files += 1;
        }
    }
    for edge in &edges {
        match edge.class {
            EvidenceClass::Extracted => {}
            EvidenceClass::Inferred => coverage.inferred_edges += 1,
            EvidenceClass::Ambiguous => coverage.ambiguous_edges += 1,
        }
    }
    coverage.edges = edges.len();

    let snapshot = GraphSnapshot {
        workspace_id: base.workspace_id.clone(),
        nodes: nodes.into_values().collect(),
        edges,
        coverage,
        source_digest: String::new(),
        metadata: BTreeMap::new(),
    };
    // The caller turns this snapshot into a graph, and that conversion is the
    // validation: it rejects a duplicate identity, a dangling edge and a
    // coverage that does not add up. Validating here as well meant cloning the
    // whole generation - every node and every edge - to check it a second time,
    // which was the single largest cost of patching a workspace.
    Ok((snapshot, stats))
}

/// The order a snapshot's edges are kept in: by source, target and kind.
fn edge_order(left: &GraphEdge, right: &GraphEdge) -> std::cmp::Ordering {
    left.from
        .cmp(&right.from)
        .then_with(|| left.to.cmp(&right.to))
        .then_with(|| left.kind.cmp(&right.kind))
}

/// Compare an edge with a key of that same order, without building the key.
fn edge_key_order(edge: &GraphEdge, key: &(NodeId, NodeId, EdgeKind)) -> std::cmp::Ordering {
    edge.from
        .cmp(&key.0)
        .then_with(|| edge.to.cmp(&key.1))
        .then_with(|| edge.kind.cmp(&key.2))
}

fn reference_order(left: &ReferenceEvidence, right: &ReferenceEvidence) -> std::cmp::Ordering {
    left.path
        .cmp(&right.path)
        .then_with(|| left.range.start_byte.cmp(&right.range.start_byte))
        .then_with(|| left.range.end_byte.cmp(&right.range.end_byte))
        .then_with(|| left.spelling.cmp(&right.spelling))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::CodeGraph;
    use crate::resolution::SymbolKind;
    use crate::syntax::SourceRange;

    const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";

    fn file_node(path: &str) -> GraphNode {
        GraphNode {
            id: NodeId::file(Path::new(path)),
            kind: NodeKind::File,
            name: path.to_owned(),
            path: PathBuf::from(path),
            range: None,
        }
    }

    fn symbol_node(path: &str, name: &str, start: usize, end: usize) -> GraphNode {
        let id = SymbolId {
            workspace_id: WORKSPACE.parse().expect("a workspace id"),
            path: PathBuf::from(path),
            start_byte: start,
            end_byte: end,
            kind: SymbolKind::Function,
        };
        GraphNode {
            id: NodeId::symbol(&id),
            kind: NodeKind::Symbol(SymbolKind::Function),
            name: name.to_owned(),
            path: PathBuf::from(path),
            range: Some(SourceRange {
                start_byte: start,
                end_byte: end,
            }),
        }
    }

    fn edge(from: &GraphNode, to: &GraphNode, kind: EdgeKind) -> GraphEdge {
        GraphEdge {
            from: from.id.clone(),
            to: to.id.clone(),
            kind,
            class: EvidenceClass::Extracted,
            references: vec![ReferenceEvidence {
                path: from.path.clone(),
                range: SourceRange {
                    start_byte: 0,
                    end_byte: 1,
                },
                spelling: to.name.clone(),
                state: crate::resolution::CandidateState::UniqueCandidate,
            }],
        }
    }

    fn snapshot(nodes: Vec<GraphNode>, edges: Vec<GraphEdge>) -> GraphSnapshot {
        let mut coverage = GraphCoverage::default();
        for node in &nodes {
            if node.kind.is_symbol() {
                coverage.symbols += 1;
            } else {
                coverage.files += 1;
            }
        }
        for edge in &edges {
            match edge.class {
                EvidenceClass::Extracted => {}
                EvidenceClass::Inferred => coverage.inferred_edges += 1,
                EvidenceClass::Ambiguous => coverage.ambiguous_edges += 1,
            }
        }
        coverage.edges = edges.len();
        GraphSnapshot {
            workspace_id: WORKSPACE.to_owned(),
            nodes,
            edges,
            coverage,
            source_digest: String::new(),
            metadata: BTreeMap::new(),
        }
    }

    fn base_generation() -> GraphSnapshot {
        let a_file = file_node("src/a.rs");
        let a_symbol = symbol_node("src/a.rs", "answer", 0, 10);
        let b_file = file_node("src/b.rs");
        let b_symbol = symbol_node("src/b.rs", "caller", 0, 20);
        snapshot(
            vec![
                a_file.clone(),
                a_symbol.clone(),
                b_file.clone(),
                b_symbol.clone(),
            ],
            vec![
                edge(&a_file, &a_symbol, EdgeKind::Contains),
                edge(&b_file, &b_symbol, EdgeKind::Contains),
                edge(&b_symbol, &a_symbol, EdgeKind::Calls),
            ],
        )
    }

    fn affected(paths: &[&str]) -> BTreeSet<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn a_moved_fingerprint_is_one_changed_file() {
        let mut stored = FileManifest::default();
        for (path, fingerprint) in [("src/a.rs", "10:1"), ("src/b.rs", "20:2")] {
            stored.files.insert(
                path.to_owned(),
                FileRecord {
                    fingerprint: fingerprint.to_owned(),
                    stat: FileStat::default(),
                },
            );
        }
        let mut current = BTreeMap::new();
        current.insert("src/a.rs".to_owned(), "10:9".to_owned());
        current.insert("src/b.rs".to_owned(), "20:2".to_owned());
        current.insert("src/c.rs".to_owned(), "30:3".to_owned());
        let delta = compute_delta(&stored, &current);
        assert_eq!(delta.changed, vec![PathBuf::from("src/a.rs")]);
        assert_eq!(delta.added, vec![PathBuf::from("src/c.rs")]);
        assert!(delta.deleted.is_empty());
        assert!(is_incremental_candidate(&delta, 6));
        assert!(
            !is_incremental_candidate(&delta, 4),
            "two of four files is not a patch"
        );
    }

    #[test]
    fn a_merge_replaces_the_affected_region_and_repoints_unchanged_edges() {
        let base = base_generation();
        // The changed file re-declares `answer` at a different range, which is
        // what moving code inside a file does to a declaration's identity.
        let a_file = file_node("src/a.rs");
        let moved = symbol_node("src/a.rs", "answer", 40, 50);
        let fresh = snapshot(
            vec![a_file.clone(), moved.clone()],
            vec![edge(&a_file, &moved, EdgeKind::Contains)],
        );
        let stored = FileManifest::default();
        let (merged, stats) = merge_snapshot(
            &base,
            &fresh,
            &affected(&["src/a.rs"]),
            CarriedCoverage::default(),
        )
        .expect("the merge");
        let graph = CodeGraph::from_snapshot(merged.clone()).expect("a consistent graph");
        assert_eq!(
            stats.repaired_edges, 1,
            "the unchanged caller is re-pointed"
        );
        assert_eq!(stats.dropped_edges, 0);
        let caller = symbol_node("src/b.rs", "caller", 0, 20);
        assert!(
            graph
                .edges()
                .iter()
                .any(|edge| edge.from == caller.id && edge.to == moved.id),
            "the caller still points at the declaration by its new identity"
        );
        assert_eq!(graph.coverage().files, 2);
        assert_eq!(graph.coverage().symbols, 2);
        let _ = stored;
    }

    #[test]
    fn an_ambiguous_target_drops_the_edge_instead_of_guessing() {
        let base = base_generation();
        let a_file = file_node("src/a.rs");
        let first = symbol_node("src/a.rs", "answer", 40, 50);
        let second = symbol_node("src/a.rs", "answer", 60, 70);
        let fresh = snapshot(
            vec![a_file.clone(), first.clone(), second.clone()],
            vec![
                edge(&a_file, &first, EdgeKind::Contains),
                edge(&a_file, &second, EdgeKind::Contains),
            ],
        );
        let (merged, stats) = merge_snapshot(
            &base,
            &fresh,
            &affected(&["src/a.rs"]),
            CarriedCoverage::default(),
        )
        .expect("the merge");
        assert_eq!(stats.repaired_edges, 0);
        assert_eq!(stats.dropped_edges, 1, "the caller's target is ambiguous");
        let graph = CodeGraph::from_snapshot(merged).expect("a consistent graph");
        let caller = symbol_node("src/b.rs", "caller", 0, 20);
        assert!(
            !graph
                .edges()
                .iter()
                .any(|edge| edge.from == caller.id && edge.kind == EdgeKind::Calls),
            "no guessed call edge survives"
        );
    }

    #[test]
    fn a_deleted_file_takes_its_declarations_and_their_edges() {
        let base = base_generation();
        let fresh = snapshot(Vec::new(), Vec::new());
        let (merged, stats) = merge_snapshot(
            &base,
            &fresh,
            &affected(&["src/a.rs"]),
            CarriedCoverage::default(),
        )
        .expect("the merge");
        assert_eq!(stats.dropped_edges, 1);
        let graph = CodeGraph::from_snapshot(merged).expect("a consistent graph");
        assert!(
            graph
                .nodes()
                .all(|node| node.path.as_path() != Path::new("src/a.rs")),
            "the deleted file's region is gone"
        );
        assert_eq!(graph.coverage().files, 1);
    }
}

// probe4
