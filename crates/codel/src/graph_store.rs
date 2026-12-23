//! Durable graph storage on the segment/shard engine.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rustc_hash::{FxHashMap, FxHashSet};
use std::fs;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::WorkspaceId;
use crate::graph::{CodeGraph, GraphCoverage, GraphEdge, GraphNode, GraphSnapshot};
use crate::storage::SeqNo;
use crate::storage::StorageError;
use crate::storage::segment::SegmentId;
use crate::storage::shard::{LiveTypedRow, Shard, ShardConfig, ShardSnapshot, StoredTypedDoc};
use crate::store::{
    MAX_STORE_BYTES, STORE_SCHEMA_VERSION, StoreError, describe, hex_digest, keep_untracked,
    sync_directory,
};

/// Sub-directory of a workspace's store that holds the graph shard.
pub const GRAPH_SHARD_DIR: &str = "graph.shard";

/// Lock file a save and a load take around the shard.
const STORE_LOCK_FILE: &str = "store.lock";

/// Document id of the shard's own manifest.
pub const GRAPH_MANIFEST_DOC: &str = "manifest";

/// Format version of a stored graph generation.
const GRAPH_SCHEMA_VERSION: u32 = 4;

/// Prefix of a node document id.
const NODE_DOC_PREFIX: &str = "node:";

/// Prefix of an edge document id.
const EDGE_DOC_PREFIX: &str = "edge:";

/// Top-level field a graph document keeps its own content fingerprint in.
const FINGERPRINT_FIELD: &str = "f";

/// Top-level field a graph document keeps its body in.
const BODY_FIELD: &str = "b";

/// The top-level fields of a stored graph document besides its body.
const ENVELOPE_FIELDS: &[&str] = &[FINGERPRINT_FIELD, PATH_FIELD, TARGET_PATH_FIELD];

/// Bits a fingerprint keeps, so its `f64` column value is exact.
const FINGERPRINT_MASK: u64 = (1 << 52) - 1;

/// Documents folded per task by the load's digest check.
const DIGEST_CHUNK: usize = 16_384;

/// Top-level field a document keeps the path it sits in.
const PATH_FIELD: &str = "s";

/// Top-level field an edge document keeps the path its target sits in.
const TARGET_PATH_FIELD: &str = "t";

/// FNV-1a offset basis, shared by every fingerprint this module folds.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

/// FNV-1a prime.
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Bytes a document id buffer starts with.
const ID_CAPACITY: usize = 96;

/// Graph file the previous format wrote into the workspace directory.
const LEGACY_GRAPH_FILE: &str = "graph.json";
/// Previous generation of the legacy format.
const LEGACY_GRAPH_PREVIOUS_FILE: &str = "graph.prev.json";
/// Temporary file the legacy save renamed into place.
const LEGACY_GRAPH_TEMP_FILE: &str = "graph.json.tmp";

/// File that names the manifest the current shard generation was published
/// with.
const GENERATION_SIDECAR: &str = "graph.generation.json";

/// Temporary file the side-car is renamed from.
const GENERATION_SIDECAR_TEMP: &str = "graph.generation.tmp";

/// Merge policy the graph shard is opened with.
fn graph_shard_config() -> ShardConfig {
    ShardConfig::default()
}

/// Shard directories with a merge pass already queued, so a burst of saves does
/// not stack threads all waiting on the same store lock.
static SCHEDULED_MERGES: LazyLock<Mutex<FxHashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(FxHashSet::default()));

/// When each shard's last merge pass finished.
static MERGED_AT: LazyLock<Mutex<FxHashMap<PathBuf, Instant>>> =
    LazyLock::new(|| Mutex::new(FxHashMap::default()));

/// How long a shard is left alone after a merge pass finished.
const MERGE_QUIET: std::time::Duration = std::time::Duration::from_secs(1);

/// Whether a save hands its merge pass to a background thread.
static BACKGROUND_MERGES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Turn the background merge pass on or off for this process.
pub fn set_background_merges(enabled: bool) {
    BACKGROUND_MERGES.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

/// Compact a shard off the save's critical path, right after the save returned.
fn schedule_merge_pass(directory: &Path, shard_dir: &Path) {
    if !BACKGROUND_MERGES.load(std::sync::atomic::Ordering::Relaxed) {
        // The save calling this still holds the store lock, so the pass runs
        // on the lock it already has instead of waiting for itself.
        if let Err(error) = merge_pass(directory, shard_dir) {
            eprintln!("codel: graph merge failed: {error}");
        }
        return;
    }
    let queued = {
        let recent = {
            let merged = MERGED_AT.lock().unwrap_or_else(|error| error.into_inner());
            merged
                .get(shard_dir)
                .is_some_and(|last| last.elapsed() < MERGE_QUIET)
        };
        if recent {
            return;
        }
        let mut pending = SCHEDULED_MERGES
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        pending.insert(shard_dir.to_path_buf())
    };
    if !queued {
        return;
    }
    let workspace = directory.to_path_buf();
    let shard_dir = shard_dir.to_path_buf();
    let queued_shard = shard_dir.clone();
    let spawned = std::thread::Builder::new()
        .name("codel-graph-merge".to_owned())
        .spawn(move || {
            if let Err(error) = merge_pass_locked(&workspace, &shard_dir) {
                eprintln!("codel: background graph merge failed: {error}");
            }
            let mut merged = MERGED_AT.lock().unwrap_or_else(|error| error.into_inner());
            merged.insert(shard_dir.clone(), Instant::now());
            let mut pending = SCHEDULED_MERGES
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            pending.remove(&shard_dir);
        });
    if let Err(error) = spawned {
        // Nothing is lost: the shard is complete without the merge, and the
        // save after this one queues it again.
        eprintln!("codel: background graph merge not started: {error}");
        let mut pending = SCHEDULED_MERGES
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        pending.remove(&queued_shard);
    }
}

/// One merge pass on a shard taken under the store lock, then the side-car
/// pointed at the generation the merge published.
fn merge_pass_locked(directory: &Path, shard_dir: &Path) -> Result<(), StoreError> {
    let _lock = StoreLock::exclusive(directory)?;
    merge_pass(directory, shard_dir)
}

/// The pass itself, for a caller that already holds the store lock - the save
/// that runs it in its own thread of control, and never beside the lock it
/// holds on another descriptor.
fn merge_pass(directory: &Path, shard_dir: &Path) -> Result<(), StoreError> {
    // A pass queued by a save runs on another thread, so a `remove` that landed
    // in between has already taken the generations this pass was queued for.
    // Opening the shard would create the removed directory again and publish an
    // empty one beside the rebuild. The exclusive store lock is held here, so
    // this check is not raced by a remove.
    if !shard_dir.is_dir() {
        return Ok(());
    }
    let shard = Shard::open_with(shard_dir, graph_shard_config())
        .map_err(|error| StoreError::Corrupt(format!("graph shard open: {error}")))?;
    shard
        .merge_pass()
        .map_err(|error| StoreError::Corrupt(format!("graph merge pass: {error}")))?;
    let sidecar = fs::read(directory.join(GENERATION_SIDECAR))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<GenerationSidecar>(&bytes).ok());
    if let Some(sidecar) = sidecar {
        write_sidecar(directory, shard.snapshot().generation(), &sidecar.manifest)?;
    }
    Ok(())
}

/// Fold the generation back into one segment once it holds a second copy of
/// everything.
fn compact_duplicate_copies(shard: &Shard) -> Result<(), StorageError> {
    let snapshot = shard.snapshot();
    let ids: Vec<SegmentId> = snapshot
        .segments()
        .iter()
        .map(|meta| meta.id.clone())
        .collect();
    if ids.len() < 2 {
        return Ok(());
    }
    let largest = snapshot
        .segments()
        .iter()
        .map(|meta| meta.size_bytes)
        .max()
        .unwrap_or(0);
    let total: u64 = snapshot.segments().iter().map(|meta| meta.size_bytes).sum();
    drop(snapshot);
    if total <= largest.saturating_mul(2) {
        return Ok(());
    }
    if std::env::var_os("CODEL_TIMING").is_some() {
        eprintln!(
            "codel-timing: compact-duplicate-copies merge {} segments",
            ids.len()
        );
    }
    shard.merge(&ids).map(|_| ())
}

/// The side-car: which generation a manifest belongs to, and the manifest.
#[derive(Deserialize, Serialize)]
struct GenerationSidecar {
    shard_generation: u64,
    manifest: StoredGraphManifest,
}

/// One decoded graph document, before the load splits the two kinds apart.
enum StoredObject {
    /// A `node:` document.
    Node(GraphNode),
    /// An `edge:` document.
    Edge(GraphEdge),
}

/// Whether a stored document belongs to the graph rather than to the store's
/// own bookkeeping.
fn is_graph_document(id: &str) -> bool {
    id.starts_with(NODE_DOC_PREFIX) || id.starts_with(EDGE_DOC_PREFIX)
}

/// The number a doc-values column holds, as the integer the envelope wrote.
fn stored_number(stored: i64) -> u64 {
    #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
    {
        f64::from_bits(stored as u64) as u64
    }
}

/// The fingerprint a stored graph document carries, or the error naming it.
fn document_fingerprint(id: &str, source: &Value) -> Result<u64, StoreError> {
    source
        .get(FINGERPRINT_FIELD)
        .and_then(Value::as_u64)
        .ok_or_else(|| StoreError::Corrupt(format!("graph document '{id}' carries no fingerprint")))
}

/// The paths a stored document is filed under, read from the columns its
/// envelope carries. A document an earlier schema wrote carries none.
fn document_paths(source: &Value) -> DocumentPaths {
    let column = |field: &str| {
        source
            .get(field)
            .and_then(Value::as_f64)
            .map(|value| value as u64)
    };
    (column(PATH_FIELD), column(TARGET_PATH_FIELD))
}

/// The paths a stored document's body names, for a copy that carries no
/// column for them.
fn document_body_paths(id: &str, source: &Value) -> DocumentPaths {
    if !is_graph_document(id) {
        return (None, None);
    }
    let Some(body) = source.get(BODY_FIELD) else {
        return (None, None);
    };
    let text = |field: &str| body.get(field).and_then(Value::as_str);
    if id.starts_with(NODE_DOC_PREFIX) {
        (text("path").map(|path| path_hash(Path::new(path))), None)
    } else {
        (
            text("from").and_then(node_id_path_hash),
            text("to").and_then(node_id_path_hash),
        )
    }
}

/// The doc-values terms a document is filed under: its own path, and the path
/// an edge points at.
type DocumentPaths = (Option<u64>, Option<u64>);

/// What one document contributes to a generation digest: its fingerprint, and
/// the paths it is filed under.
type DocumentContribution = (u64, DocumentPaths);

/// One restored document: its id, its content fingerprint, and the paths it is
/// filed under.
type DocumentFingerprint = (String, u64, DocumentPaths);

/// The paths a stored document accounts for: the columns it was filed under,
/// or what its body names when a column is missing.
fn document_accounted_paths(id: &str, source: &Value) -> DocumentPaths {
    let (path, target) = document_paths(source);
    let (body_path, body_target) = document_body_paths(id, source);
    (path.or(body_path), target.or(body_target))
}

/// The paths a document is filed under, falling back to the ones its body
/// names.
fn document_digest_paths(source: &Value, object: &StoredObject) -> DocumentPaths {
    let (path, target) = document_paths(source);
    match object {
        StoredObject::Node(node) => (path.or_else(|| Some(path_hash(&node.path))), target),
        StoredObject::Edge(edge) => (
            path.or_else(|| node_id_path_hash(edge.from.as_str())),
            target.or_else(|| node_id_path_hash(edge.to.as_str())),
        ),
    }
}

/// Decode one stored body into its node or edge.
fn decode_document_body(id: &str, body: &str) -> Result<Option<StoredObject>, StorageError> {
    if !is_graph_document(id) {
        return Ok(None);
    }
    let decoded = if id.starts_with(NODE_DOC_PREFIX) {
        serde_json::from_str::<GraphNode>(body).map(StoredObject::Node)
    } else {
        serde_json::from_str::<GraphEdge>(body).map(StoredObject::Edge)
    };
    decoded
        .map(Some)
        .map_err(|error| StorageError::CorruptSection {
            section: "Stored",
            reason: format!("graph document '{id}' has an unreadable body: {error}"),
        })
}

/// The content fingerprint of every graph document, in the order read, with the
/// paths it is filed under.
type DocumentFingerprints = Vec<DocumentFingerprint>;

/// Error for a shard read that could not answer with the live documents.
fn unreadable_documents(error: StorageError) -> StoreError {
    StoreError::Corrupt(format!("graph documents could not be read: {error}"))
}

/// Every stored graph document, with each body decoded straight into its node
/// or edge as the body column is parsed.
fn read_documents_typed(
    snapshot: &ShardSnapshot,
) -> Result<(DocumentFingerprints, Vec<StoredObject>, Option<StoreError>), StoreError> {
    let phase = Phase::start("live-documents-typed");
    let rows = snapshot
        .take_all_live_typed(BODY_FIELD, ENVELOPE_FIELDS, decode_document_body)
        .map_err(unreadable_documents)?;
    let mut documents: DocumentFingerprints = Vec::with_capacity(rows.len());
    let mut objects: Vec<StoredObject> = Vec::with_capacity(rows.len());
    let mut body_error: Option<StoreError> = None;
    for row in rows {
        match row {
            LiveTypedRow::Typed(StoredTypedDoc {
                id, fields, body, ..
            }) => {
                let Some(body) = body else {
                    continue;
                };
                let fingerprint = document_fingerprint(&id, &fields)?;
                let paths = document_digest_paths(&fields, &body);
                documents.push((id, fingerprint, paths));
                objects.push(body);
            }
            LiveTypedRow::Values(doc) => {
                if !is_graph_document(&doc.id) {
                    continue;
                }
                let fingerprint = document_fingerprint(&doc.id, &doc.source)?;
                let paths = document_accounted_paths(&doc.id, &doc.source);
                let mut source = doc.source;
                let body = source.get_mut(BODY_FIELD).map(Value::take).ok_or_else(|| {
                    StoreError::Corrupt(format!("graph document '{}' has no body", doc.id))
                })?;
                let object = if doc.id.starts_with(NODE_DOC_PREFIX) {
                    serde_json::from_value::<GraphNode>(body).map(StoredObject::Node)
                } else {
                    serde_json::from_value::<GraphEdge>(body).map(StoredObject::Edge)
                };
                match object {
                    Ok(object) => {
                        let paths = document_digest_paths(&source, &object);
                        documents.push((doc.id.clone(), fingerprint, paths));
                        objects.push(object);
                    }
                    Err(error) => {
                        if body_error.is_none() {
                            body_error = Some(StoreError::Corrupt(format!(
                                "graph document '{}' has an unreadable body: {error}",
                                doc.id
                            )));
                        }
                        // The row still accounts for the paths its columns name.
                        documents.push((doc.id.clone(), fingerprint, paths));
                    }
                }
            }
        }
    }
    drop(phase);
    Ok((documents, objects, body_error))
}

/// One store phase, timed on drop.
struct Phase {
    name: &'static str,
    started: std::time::Instant,
}

impl Phase {
    fn start(name: &'static str) -> Self {
        Self {
            name,
            started: std::time::Instant::now(),
        }
    }
}

impl Drop for Phase {
    fn drop(&mut self) {
        if std::env::var_os("CODEL_TIMING").is_some() {
            eprintln!(
                "codel-timing: store-{} {} ms",
                self.name,
                self.started.elapsed().as_millis()
            );
        }
    }
}

/// Advisory lock held for as long as a shard operation runs.
struct StoreLock {
    file: fs::File,
}

impl StoreLock {
    /// Take the writer lock; `None` when the store cannot be opened for it.
    fn exclusive(directory: &Path) -> Result<Self, StoreError> {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(directory.join(STORE_LOCK_FILE))?;
        fs2::FileExt::lock_exclusive(&file)?;
        Ok(Self { file })
    }

    /// Take the reader lock; `None` when the store cannot be opened for it.
    fn shared(directory: &Path) -> Option<Self> {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(directory.join(STORE_LOCK_FILE))
            .ok()?;
        fs2::FileExt::lock_shared(&file).ok()?;
        Some(Self { file })
    }
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

/// Durable store for one workspace's candidate graph.
#[derive(Clone, Debug)]
pub struct GraphStore {
    root: PathBuf,
    workspace_id: WorkspaceId,
}

/// A persisted graph: the graph itself, the source digest it was built from,
/// and the per-path fingerprints that decide when it is stale.
type StoredGraph = (CodeGraph, String, BTreeMap<String, String>);

impl GraphStore {
    /// Bind a graph store root to one workspace identity.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>, workspace_id: WorkspaceId) -> Self {
        Self {
            root: root.into(),
            workspace_id,
        }
    }

    /// This workspace's isolated graph directory.
    #[must_use]
    pub fn workspace_dir(&self) -> PathBuf {
        self.root.join(self.workspace_id.to_string())
    }

    /// Directory the graph's shard writes its segments and manifest into.
    #[must_use]
    pub fn shard_dir(&self) -> PathBuf {
        self.workspace_dir().join(GRAPH_SHARD_DIR)
    }

    /// Persist one graph snapshot.
    pub fn save(&self, graph: &CodeGraph) -> Result<(), StoreError> {
        self.save_with_digest(graph, "")
    }

    /// Persist one graph snapshot together with a source manifest digest.
    pub fn save_with_digest(
        &self,
        graph: &CodeGraph,
        source_digest: &str,
    ) -> Result<(), StoreError> {
        self.save_with_digest_and_metadata(graph, source_digest, &BTreeMap::new())
    }

    /// Persist one graph snapshot with source and enrichment metadata.
    pub fn save_with_digest_and_metadata(
        &self,
        graph: &CodeGraph,
        source_digest: &str,
        metadata: &BTreeMap<String, String>,
    ) -> Result<(), StoreError> {
        self.save_generation(graph, source_digest, metadata, &BTreeSet::new())
    }

    /// Persist a generation whose documents for `unchanged` paths are already
    /// stored verbatim.
    pub fn save_incremental(
        &self,
        graph: &CodeGraph,
        source_digest: &str,
        metadata: &BTreeMap<String, String>,
        unchanged: &BTreeSet<PathBuf>,
    ) -> Result<(), StoreError> {
        self.save_generation(graph, source_digest, metadata, unchanged)
    }

    fn save_generation(
        &self,
        graph: &CodeGraph,
        source_digest: &str,
        metadata: &BTreeMap<String, String>,
        unchanged: &BTreeSet<PathBuf>,
    ) -> Result<(), StoreError> {
        if self.publish_generation(graph, source_digest, metadata, unchanged, true)? {
            return Ok(());
        }
        eprintln!(
            "codel: graph delta could not account for the published generation; saving the whole graph"
        );
        // A rebuild reads the whole fingerprint column and cannot fail its own
        // accounting, so `false` here would mean the save published nothing.
        if !self.publish_generation(graph, source_digest, metadata, &BTreeSet::new(), false)? {
            return Err(StoreError::Corrupt(
                "graph could not be published in full".to_owned(),
            ));
        }
        Ok(())
    }

    /// Publish a generation, extending the published one for `unchanged` paths.
    fn publish_generation(
        &self,
        graph: &CodeGraph,
        source_digest: &str,
        metadata: &BTreeMap<String, String>,
        unchanged: &BTreeSet<PathBuf>,
        extend: bool,
    ) -> Result<bool, StoreError> {
        if graph.workspace_id() != self.workspace_id {
            return Err(StoreError::WorkspaceMismatch {
                found: graph.workspace_id().to_string(),
                expected: self.workspace_id.to_string(),
            });
        }

        let directory = self.workspace_dir();
        let total = std::time::Instant::now();
        let phase = Phase::start("prep");
        // One ignore file at the store ROOT covers every workspace directory
        // below it, whatever store root an embedder picked.
        keep_untracked(&self.root)?;
        fs::create_dir_all(&directory)?;
        drop(phase);

        let shard_dir = self.shard_dir();
        let phase = Phase::start("lock");
        let _lock = StoreLock::exclusive(&directory)?;
        drop(phase);
        let phase = Phase::start("open-write");
        let shard = self.open_shard_for_write(&shard_dir)?;
        drop(phase);
        // Segments a crash left behind are unreachable from any manifest; they
        // are the only files this removes.
        let phase = Phase::start("gc");
        let _ = shard.gc_orphans();
        drop(phase);
        let snapshot = shard.snapshot();
        let generation = snapshot.generation();
        let phase = Phase::start("sidecar-read");
        let sidecar = read_sidecar(&directory, generation);
        drop(phase);
        let at_published_generation = sidecar.is_some();
        let previous = match sidecar {
            Some(manifest) => Some(manifest),
            None => match read_manifest(&snapshot) {
                Ok(manifest) => manifest,
                Err(error) => {
                    eprintln!(
                        "codel: graph manifest unreadable, replacing the generation: {error}"
                    );
                    None
                }
            },
        };
        let manifest_doc = if at_published_generation || previous.is_none() {
            None
        } else {
            snapshot.doc(GRAPH_MANIFEST_DOC).ok().flatten()
        };
        let counted = at_published_generation
            || previous.as_ref().is_some_and(|manifest| {
                snapshot.live_docs()
                    == manifest.document_count + usize::from(manifest_doc.is_some())
            });
        let deleted_after = manifest_doc.as_ref().is_some_and(|doc| {
            snapshot
                .deletes()
                .values()
                .any(|delete_seq| *delete_seq > doc.seq_no)
        });
        let summaries: Option<&BTreeMap<String, PathDocuments>> = previous
            .as_ref()
            .map(|manifest| &manifest.paths)
            .filter(|paths| !paths.is_empty() && !deleted_after);
        let extends = extend && summaries.is_some() && counted;
        let watermark: Option<SeqNo> = match summaries {
            None => None,
            Some(_) if at_published_generation => Some(SeqNo::MAX),
            Some(_) => manifest_doc.as_ref().map(|doc| doc.seq_no),
        };
        if std::env::var_os("CODEL_TIMING").is_some() {
            eprintln!(
                "codel-timing: store-extend extend={extends} sidecar={at_published_generation} counted={counted} manifest={} paths={} scanned={}",
                previous
                    .as_ref()
                    .map_or(0, |manifest| manifest.document_count),
                previous.as_ref().map_or(0, |manifest| manifest.paths.len()),
                if extends {
                    "none".to_owned()
                } else {
                    watermark.map_or_else(|| "whole".to_owned(), |since| format!("above {since}"))
                }
            );
        }
        let incremental = extends;
        let carried: FxHashSet<u64> = match summaries {
            Some(summaries) if !unchanged.is_empty() => unchanged
                .iter()
                .filter(|path| summaries.contains_key(&*path.to_string_lossy()))
                .map(|path| path_hash(path))
                .collect(),
            _ => FxHashSet::default(),
        };
        let phase = Phase::start("stored-fingerprints");
        let stored: Option<FxHashMap<u64, u64>> = if incremental {
            None
        } else {
            let capacity = if watermark.is_some() {
                0
            } else {
                usize::try_from(snapshot.doc_count()).unwrap_or(0)
            };
            let mut table: FxHashMap<u64, u64> =
                FxHashMap::with_capacity_and_hasher(capacity, Default::default());
            let mut visit = |id: &str, value: Option<i64>| {
                if let Some(bits) = value {
                    table.insert(fold(FNV_OFFSET, id.as_bytes()), decode_number(bits));
                }
            };
            match watermark {
                Some(since) => {
                    snapshot.for_each_live_number_after(FINGERPRINT_FIELD, since, &mut visit)
                }
                None => snapshot.for_each_live_number(FINGERPRINT_FIELD, &mut visit),
            }
            .map_err(|error| {
                StoreError::Corrupt(format!("graph fingerprints could not be read: {error}"))
            })?;
            Some(table)
        };
        drop(phase);

        let record = Phase::start("record");
        let mut total_bytes = 0u64;
        let coverage = graph.coverage();
        let nodes: Vec<&GraphNode> = graph.nodes().collect();

        let mut unique_paths: FxHashSet<&Path> =
            FxHashSet::with_capacity_and_hasher(nodes.len(), Default::default());
        for node in &nodes {
            unique_paths.insert(node.path.as_path());
        }
        let mut files: Vec<String> = unique_paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        files.sort_unstable();
        drop(unique_paths);

        let phase = Phase::start("record-edge-order");
        let mut seen: FxHashMap<u64, u32> =
            FxHashMap::with_capacity_and_hasher(graph.edges().len(), Default::default());
        let mut edge_ordinals: Vec<u32> = Vec::with_capacity(graph.edges().len());
        for edge in graph.edges() {
            let ordinal = seen.entry(edge_document_id_hash(edge, 0)).or_insert(0);
            edge_ordinals.push(*ordinal);
            *ordinal += 1;
        }
        drop(phase);

        let phase = Phase::start("record-documents");
        let node_documents = nodes
            .par_iter()
            .map_init(
                || String::with_capacity(ID_CAPACITY),
                |id, node| {
                    id.clear();
                    id.push_str(NODE_DOC_PREFIX);
                    id.push_str(node.id.as_str());
                    // A node document names the file it sits in, so a later
                    // save finds it when that file changes.
                    record_document(
                        id,
                        stored.as_ref(),
                        carried.contains(&path_hash(&node.path)),
                        (Some(path_hash(&node.path)), None),
                        || serde_json::to_vec(node),
                    )
                },
            )
            .collect::<Result<Vec<RecordedDocument>, StoreError>>()?;
        let edge_documents = graph
            .edges()
            .par_iter()
            .zip(edge_ordinals.par_iter())
            .map_init(
                || String::with_capacity(ID_CAPACITY),
                |id, (edge, ordinal)| {
                    id.clear();
                    push_edge_document_id(id, edge, *ordinal);
                    let source = node_id_path_hash(edge.from.as_str());
                    let target = node_id_path_hash(edge.to.as_str());
                    let stored_carried =
                        |path: Option<u64>| path.is_some_and(|path| carried.contains(&path));
                    let unchanged = stored_carried(source) && stored_carried(target);
                    // An edge document names both files it spans: a change to
                    // either of them can leave it stale.
                    record_document(id, stored.as_ref(), unchanged, (source, target), || {
                        serde_json::to_vec(edge)
                    })
                },
            )
            .collect::<Result<Vec<RecordedDocument>, StoreError>>()?;

        drop(phase);
        let phase = Phase::start("record-digest");
        let mut ids: FxHashSet<u64> = FxHashSet::with_capacity_and_hasher(
            node_documents.len() + edge_documents.len(),
            Default::default(),
        );
        let mut fresh_paths: FxHashMap<u64, PathDocuments> = FxHashMap::default();
        // Documents the walk built but has not yet decided to append; a document
        // every path of which stood still is the one the shard already holds.
        let mut pending: Vec<PendingWrite> =
            Vec::with_capacity(node_documents.len() + edge_documents.len());
        for document in node_documents.into_iter().chain(edge_documents) {
            ids.insert(document.id_hash);
            total_bytes = total_bytes.saturating_add(document.bytes);
            if let Some(fingerprint) = document.fingerprint {
                for path in named_paths(document.paths) {
                    let summary = fresh_paths.entry(path).or_default();
                    summary.count += 1;
                    summary.digest = summary.digest.wrapping_add(path_digest(
                        document.id_hash,
                        fingerprint,
                        path,
                    ));
                }
            }
            if let Some(written) = document.written {
                pending.push(PendingWrite {
                    paths: document.paths,
                    fingerprint: document.fingerprint,
                    document: written,
                });
            }
        }
        let document_count = ids.len();

        if total_bytes > MAX_STORE_BYTES {
            return Err(StoreError::TooLarge {
                bytes: total_bytes,
                max: MAX_STORE_BYTES,
            });
        }

        let mut standing: FxHashSet<u64> = FxHashSet::default();
        let mut changed_paths: Vec<u64> = Vec::new();
        for (path, summary) in summaries.into_iter().flatten() {
            let hash = path_hash(Path::new(path));
            if carried.contains(&hash) || fresh_paths.get(&hash) == Some(summary) {
                standing.insert(hash);
            } else {
                changed_paths.push(hash);
            }
        }
        let mut digest = if incremental {
            previous
                .as_ref()
                .map_or(0, |manifest| manifest.graph_digest)
        } else {
            fresh_paths
                .values()
                .map(|summary| summary.digest)
                .fold(0u64, u64::wrapping_add)
        };

        let pending: Vec<PendingWrite> = pending
            .into_iter()
            .filter(|document| {
                let mut names = 0u32;
                let mut moved = false;
                for path in named_paths(document.paths) {
                    names += 1;
                    moved |= !standing.contains(&path);
                }
                names == 0 || moved
            })
            .collect();
        drop(phase);

        let phase = Phase::start("changed-documents");
        let stale: FxHashSet<String> = if changed_paths.is_empty() {
            FxHashSet::default()
        } else {
            let terms: Vec<f64> = changed_paths.iter().map(|hash| *hash as f64).collect();
            snapshot
                .numeric_term_ids(&[PATH_FIELD, TARGET_PATH_FIELD], &terms)
                .map_err(|error| {
                    StoreError::Corrupt(format!("graph paths could not be read: {error}"))
                })?
                .into_iter()
                .collect()
        };
        let mut held: HashMap<String, DocumentContribution> = HashMap::with_capacity(stale.len());
        if !stale.is_empty() {
            let ids: Vec<&str> = stale.iter().map(String::as_str).collect();
            let envelope = snapshot
                .numeric_at(&ids, &[FINGERPRINT_FIELD, PATH_FIELD, TARGET_PATH_FIELD])
                .map_err(|error| {
                    StoreError::Corrupt(format!("graph documents could not be read: {error}"))
                })?;
            // A copy an older build wrote carries no envelope column, and the
            // body it holds is what names its paths: those few are read whole.
            let mut without_columns: Vec<&str> = Vec::new();
            for id in &stale {
                let values = envelope.get(id).ok_or_else(|| {
                    StoreError::Corrupt(format!("graph document '{id}' is not live"))
                })?;
                let fingerprint = values.first().copied().flatten();
                let path = values.get(1).copied().flatten();
                let target = values.get(2).copied().flatten();
                match (fingerprint, path) {
                    (Some(fingerprint), Some(path)) => {
                        held.insert(
                            id.clone(),
                            (
                                stored_number(fingerprint),
                                (Some(stored_number(path)), target.map(stored_number)),
                            ),
                        );
                    }
                    _ => without_columns.push(id.as_str()),
                }
            }
            if !without_columns.is_empty() {
                let documents = snapshot.docs(&without_columns).map_err(|error| {
                    StoreError::Corrupt(format!("graph documents could not be read: {error}"))
                })?;
                for id in without_columns {
                    let doc = documents.get(id).ok_or_else(|| {
                        StoreError::Corrupt(format!("graph document '{id}' is not live"))
                    })?;
                    let fingerprint = document_fingerprint(id, &doc.source)?;
                    let paths = document_accounted_paths(id, &doc.source);
                    held.insert(id.to_owned(), (fingerprint, paths));
                }
            }
        }
        drop(phase);

        let mut writes: Vec<(String, Value)> = Vec::with_capacity(pending.len());
        for document in pending {
            let unchanged = document
                .fingerprint
                .zip(held.get(&document.document.0).map(|(stored, _)| *stored))
                .is_some_and(|(fresh, stored)| fresh == stored);
            if !unchanged {
                let (id, body) = document.document;
                let fingerprint = document.fingerprint.unwrap_or_default();
                if incremental && document.fingerprint.is_some() {
                    digest = digest.wrapping_add(document_contribution(
                        &id,
                        fingerprint,
                        document.paths,
                    ));
                }
                writes.push((id, document_envelope(fingerprint, document.paths, &body)?));
            }
        }

        let phase = Phase::start("removed-documents");
        let removed: Vec<String> = match &stored {
            Some(stored) => {
                let dropped: FxHashSet<u64> = stored
                    .keys()
                    .filter(|hash| !ids.contains(hash))
                    .copied()
                    .collect();
                if dropped.is_empty() {
                    Vec::new()
                } else {
                    let mut removed = Vec::with_capacity(dropped.len());
                    let mut visit = |id: &str| {
                        if dropped.contains(&fold(FNV_OFFSET, id.as_bytes())) {
                            removed.push(id.to_owned());
                        }
                    };
                    match watermark {
                        Some(since) => snapshot.for_each_live_id_after(since, &mut visit),
                        None => snapshot.for_each_live_id(&mut visit),
                    }
                    .map_err(|error| {
                        StoreError::Corrupt(format!(
                            "graph document ids could not be read: {error}"
                        ))
                    })?;
                    removed
                }
            }
            None => stale
                .iter()
                .filter(|id| !ids.contains(&fold(FNV_OFFSET, id.as_bytes())))
                .cloned()
                .collect(),
        };
        // Held until here for the identity pass above: the shard view is what
        // names the documents this generation drops.
        drop(snapshot);

        if incremental {
            let written: FxHashSet<&str> = writes.iter().map(|(id, _)| id.as_str()).collect();
            let dropped: FxHashSet<&str> = removed.iter().map(String::as_str).collect();
            for (id, (fingerprint, paths)) in &held {
                if !written.contains(id.as_str()) && !dropped.contains(id.as_str()) {
                    continue;
                }
                digest = digest.wrapping_sub(document_contribution(id, *fingerprint, *paths));
            }
            let rewritten = writes
                .iter()
                .filter(|(id, _)| stale.contains(id.as_str()))
                .count();
            let published = previous
                .as_ref()
                .map_or(0, |manifest| manifest.document_count);
            let accounted = published
                .saturating_sub(removed.len())
                .saturating_add(writes.len().saturating_sub(rewritten));
            if accounted != document_count {
                if std::env::var_os("CODEL_TIMING").is_some() {
                    eprintln!(
                        "codel-timing: store-unaccounted published={published} removed={} written={} rewritten={rewritten} documents={document_count}",
                        removed.len(),
                        writes.len()
                    );
                }
                return Ok(false);
            }
        }
        drop(phase);
        // The parent phase spans the walk that decides what is written, so it
        // closes once the digest and the write list are in hand.
        drop(record);
        let mut paths: BTreeMap<String, PathDocuments> = BTreeMap::new();
        for file in &files {
            let hash = path_hash(Path::new(file));
            let summary = if standing.contains(&hash) {
                // The path stood still, so what the previous manifest recorded
                // behind it is what this generation holds behind it too.
                summaries.and_then(|summaries| summaries.get(file)).copied()
            } else {
                fresh_paths.get(&hash).copied()
            };
            if let Some(summary) = summary {
                paths.insert(file.clone(), summary);
            }
        }
        let manifest = StoredGraphManifest {
            schema_version: GRAPH_SCHEMA_VERSION,
            workspace_id: self.workspace_id.to_string(),
            source_digest: source_digest.to_owned(),
            metadata: metadata.clone(),
            coverage,
            document_count,
            graph_digest: digest,
            paths,
            files: Vec::new(),
        };
        if previous.as_ref() != Some(&manifest) {
            let body = serde_json::to_value(&manifest)?;
            writes.push((GRAPH_MANIFEST_DOC.to_owned(), body));
        }
        let phase = Phase::start("append");
        let appended = !writes.is_empty() || !removed.is_empty();
        if appended {
            shard
                .commit(writes, removed)
                .map_err(|error| StoreError::Corrupt(format!("graph commit failed: {error}")))?;
        }

        drop(phase);
        let phase = Phase::start("merge-pass");
        if appended {
            schedule_merge_pass(&directory, &shard_dir);
        }
        if let Err(error) = compact_duplicate_copies(&shard) {
            eprintln!("codel: graph compaction failed: {error}");
        }

        drop(phase);
        let phase = Phase::start("publish-tail");
        let current = shard.snapshot().generation();
        if let Err(error) = write_sidecar(&directory, current, &manifest) {
            // A side-car that cannot be written only costs the next load a
            // manifest read: the shard is the authority.
            eprintln!("codel: graph generation side-car could not be written: {error}");
        }
        // The generation is durable now, so the file the previous format wrote
        // must not be read instead of it.
        self.remove_legacy_files(&directory)?;
        drop(phase);
        if std::env::var_os("CODEL_TIMING").is_some() {
            eprintln!(
                "codel-timing: store-total {} ms",
                total.elapsed().as_millis()
            );
        }
        Ok(true)
    }

    /// Load this workspace's graph, or [`None`] when no snapshot exists.
    pub fn load(&self) -> Result<Option<CodeGraph>, StoreError> {
        Ok(self.load_with_digest()?.map(|(graph, _digest)| graph))
    }

    /// Load this workspace's graph and its source manifest digest.
    pub fn load_with_digest(&self) -> Result<Option<(CodeGraph, String)>, StoreError> {
        Ok(self
            .load_with_metadata()?
            .map(|(graph, digest, _metadata)| (graph, digest)))
    }

    /// Load this workspace's graph, digest, and enrichment metadata.
    #[allow(clippy::type_complexity)]
    pub fn load_with_metadata(&self) -> Result<Option<StoredGraph>, StoreError> {
        let directory = self.workspace_dir();
        let shard_dir = directory.join(GRAPH_SHARD_DIR);
        let _lock = StoreLock::shared(&directory);
        if shard_dir.is_dir() {
            let phase = Phase::start("open-shard");
            let shard = Shard::open(&shard_dir).map_err(|error| {
                StoreError::Corrupt(format!("graph shard {}: {error}", shard_dir.display()))
            })?;
            let snapshot = shard.snapshot();
            drop(phase);
            let phase = Phase::start("manifest-read");
            let manifest = match read_sidecar(&directory, snapshot.generation()) {
                Some(manifest) => Some(manifest),
                None => read_manifest(&snapshot)?,
            };
            drop(phase);
            if let Some(manifest) = manifest {
                return self.restore(&snapshot, manifest).map(Some);
            }
        }
        self.read_legacy_files(&directory)
    }

    /// Drop every stored generation for this workspace.
    pub fn remove(&self) -> Result<(), StoreError> {
        let directory = self.workspace_dir();
        let _ = fs::create_dir_all(&directory);
        let _lock = StoreLock::exclusive(&directory)?;
        let _ = fs::remove_file(directory.join(GENERATION_SIDECAR));
        match fs::remove_dir_all(directory.join(GRAPH_SHARD_DIR)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(StoreError::Io(error)),
        }
        self.remove_legacy_files(&directory)
    }

    /// Open the shard a save writes into, rebuilding it when it cannot be read.
    fn open_shard_for_write(&self, shard_dir: &Path) -> Result<Shard, StoreError> {
        match Shard::open_with(shard_dir, graph_shard_config()) {
            Ok(shard) => Ok(shard),
            Err(error) => {
                eprintln!(
                    "codel: graph shard {} could not be opened ({error}); rebuilding it",
                    shard_dir.display()
                );
                match fs::remove_dir_all(shard_dir) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(StoreError::Io(error)),
                }
                Shard::open_with(shard_dir, graph_shard_config())
                    .map_err(|error| StoreError::Corrupt(format!("graph shard open: {error}")))
            }
        }
    }

    /// Rebuild a graph from the live documents, checked against the generation
    /// the manifest names.
    fn restore(
        &self,
        snapshot: &ShardSnapshot,
        manifest: StoredGraphManifest,
    ) -> Result<StoredGraph, StoreError> {
        if manifest.schema_version != GRAPH_SCHEMA_VERSION {
            return Err(StoreError::Schema {
                found: manifest.schema_version,
                expected: GRAPH_SCHEMA_VERSION,
            });
        }
        if manifest.workspace_id != self.workspace_id.to_string() {
            return Err(StoreError::WorkspaceMismatch {
                found: manifest.workspace_id,
                expected: self.workspace_id.to_string(),
            });
        }

        let (documents, objects, body_error) = read_documents_typed(snapshot)?;
        if documents.len() != manifest.document_count {
            return Err(StoreError::Corrupt(format!(
                "graph generation holds {} documents, the manifest recorded {}",
                documents.len(),
                manifest.document_count
            )));
        }
        let phase = Phase::start("digest-check");
        let digest = documents
            .par_chunks(DIGEST_CHUNK)
            .map(|chunk: &[DocumentFingerprint]| {
                chunk.iter().fold(0u64, |digest, (id, fingerprint, paths)| {
                    let id_hash = fold(FNV_OFFSET, id.as_bytes());
                    named_paths(*paths).fold(digest, |digest, path| {
                        digest.wrapping_add(path_digest(id_hash, *fingerprint, path))
                    })
                })
            })
            .reduce(|| 0, u64::wrapping_add);
        let digest_matches = digest == manifest.graph_digest;
        drop(phase);
        if !digest_matches {
            return Err(StoreError::Corrupt(
                "graph documents do not match the fingerprint set the manifest recorded".to_owned(),
            ));
        }
        // The generation is the one the save wrote, so a body that could not be
        // built into a document is now that document's own corruption.
        if let Some(error) = body_error {
            return Err(error);
        }
        let phase = Phase::start("graph-assembly");
        let mut nodes: Vec<GraphNode> = Vec::with_capacity(documents.len());
        let mut edges: Vec<GraphEdge> = Vec::new();
        for object in objects {
            match object {
                StoredObject::Node(node) => nodes.push(node),
                StoredObject::Edge(edge) => edges.push(edge),
            }
        }

        drop(phase);
        let phase = Phase::start("from-snapshot");
        let source_digest = manifest.source_digest.clone();
        let metadata = manifest.metadata.clone();
        let graph = CodeGraph::from_snapshot(GraphSnapshot {
            workspace_id: manifest.workspace_id,
            nodes,
            edges,
            coverage: manifest.coverage,
            source_digest: source_digest.clone(),
            metadata: metadata.clone(),
        })
        .map_err(|error| StoreError::Invalid(error.to_string()))?;
        drop(phase);
        if graph.workspace_id() != self.workspace_id {
            return Err(StoreError::WorkspaceMismatch {
                found: graph.workspace_id().to_string(),
                expected: self.workspace_id.to_string(),
            });
        }
        Ok((graph, source_digest, metadata))
    }

    /// Read the graph the previous format wrote, when nothing newer exists.
    fn read_legacy_files(&self, directory: &Path) -> Result<Option<StoredGraph>, StoreError> {
        let current = directory.join(LEGACY_GRAPH_FILE);
        let previous = directory.join(LEGACY_GRAPH_PREVIOUS_FILE);
        let mut current_error = None;
        if current.is_file() {
            match self.read_legacy_graph(&current) {
                Ok(graph) => return Ok(Some(graph)),
                Err(error) => current_error = Some(error),
            }
        }
        let mut previous_error = None;
        if previous.is_file() {
            match self.read_legacy_graph(&previous) {
                Ok(graph) => return Ok(Some(graph)),
                Err(error) => previous_error = Some(error),
            }
        }
        if current_error.is_none() && previous_error.is_none() {
            return Ok(None);
        }
        Err(StoreError::Corrupt(format!(
            "current: {}; previous: {}",
            describe(current_error),
            describe(previous_error),
        )))
    }

    fn read_legacy_graph(&self, path: &Path) -> Result<StoredGraph, StoreError> {
        let metadata = fs::metadata(path)?;
        if metadata.len() > MAX_STORE_BYTES {
            return Err(StoreError::TooLarge {
                bytes: metadata.len(),
                max: MAX_STORE_BYTES,
            });
        }
        let bytes = fs::read(path)?;
        let envelope: LegacyGraphEnvelope = serde_json::from_slice(&bytes)?;
        if envelope.schema_version != STORE_SCHEMA_VERSION {
            return Err(StoreError::Schema {
                found: envelope.schema_version,
                expected: STORE_SCHEMA_VERSION,
            });
        }
        let payload = serde_json::to_vec(&envelope.snapshot)?;
        if hex_digest(&payload) != envelope.checksum {
            return Err(StoreError::Checksum);
        }
        let digest = envelope.snapshot.source_digest.clone();
        let metadata = envelope.snapshot.metadata.clone();
        let graph = CodeGraph::from_snapshot(envelope.snapshot)
            .map_err(|error| StoreError::Invalid(error.to_string()))?;
        if graph.workspace_id() != self.workspace_id {
            return Err(StoreError::WorkspaceMismatch {
                found: graph.workspace_id().to_string(),
                expected: self.workspace_id.to_string(),
            });
        }
        Ok((graph, digest, metadata))
    }

    fn remove_legacy_files(&self, directory: &Path) -> Result<(), StoreError> {
        let mut removed = false;
        for name in [
            LEGACY_GRAPH_FILE,
            LEGACY_GRAPH_PREVIOUS_FILE,
            LEGACY_GRAPH_TEMP_FILE,
        ] {
            match fs::remove_file(directory.join(name)) {
                Ok(()) => removed = true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(StoreError::Io(error)),
            }
        }
        if removed {
            sync_directory(directory)?;
        }
        Ok(())
    }
}

/// The shard document that names the generation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredGraphManifest {
    schema_version: u32,
    workspace_id: String,
    source_digest: String,
    metadata: BTreeMap<String, String>,
    coverage: GraphCoverage,
    /// Number of graph documents the generation holds, manifest excluded.
    document_count: usize,
    /// Fingerprint of the whole generation; see [`path_digest`].
    graph_digest: u64,
    /// What the generation holds behind each path it names.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    paths: BTreeMap<String, PathDocuments>,
    /// Sorted paths an earlier schema named in place of [`Self::paths`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    files: Vec<String>,
}

/// What one generation holds behind one path.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct PathDocuments {
    /// Documents naming this path.
    count: u32,
    /// Wrapping sum of [`path_digest`] over those documents.
    digest: u64,
}

/// The envelope the previous format wrote.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LegacyGraphEnvelope {
    schema_version: u32,
    checksum: String,
    snapshot: GraphSnapshot,
}

/// The generation's manifest, or [`None`] when the shard holds none.
fn read_manifest(snapshot: &ShardSnapshot) -> Result<Option<StoredGraphManifest>, StoreError> {
    let Some(doc) = snapshot.doc(GRAPH_MANIFEST_DOC).map_err(|error| {
        StoreError::Corrupt(format!("graph manifest could not be read: {error}"))
    })?
    else {
        return Ok(None);
    };
    let schema_version = doc
        .source
        .get("schema_version")
        .and_then(Value::as_u64)
        .unwrap_or(u64::from(STORE_SCHEMA_VERSION)) as u32;
    serde_json::from_value(doc.source)
        .map(Some)
        .map_err(|error| {
            StoreError::Corrupt(format!(
                "graph manifest (schema {schema_version}) is unreadable: {error}"
            ))
        })
}

/// The manifest the side-car names for `generation`, or [`None`] when it names
/// a different one.
fn read_sidecar(directory: &Path, generation: u64) -> Option<StoredGraphManifest> {
    let bytes = fs::read(directory.join(GENERATION_SIDECAR)).ok()?;
    let sidecar: GenerationSidecar = serde_json::from_slice(&bytes).ok()?;
    (sidecar.shard_generation == generation).then_some(sidecar.manifest)
}

/// Point the side-car at the generation a shard is currently published at.
fn write_sidecar(
    directory: &Path,
    generation: u64,
    manifest: &StoredGraphManifest,
) -> Result<(), StoreError> {
    let temporary = directory.join(GENERATION_SIDECAR_TEMP);
    let bytes = serde_json::to_vec(&GenerationSidecar {
        shard_generation: generation,
        manifest: manifest.clone(),
    })?;
    fs::write(&temporary, &bytes)?;
    fs::rename(&temporary, directory.join(GENERATION_SIDECAR))?;
    sync_directory(directory)?;
    Ok(())
}

/// 52-bit FNV-1a over the paths a document is stored under and its encoded
/// body: the fingerprint a document carries.
fn content_fingerprint(paths: DocumentPaths, bytes: &[u8]) -> u64 {
    let hash = fold(FNV_OFFSET, &paths.0.unwrap_or_default().to_le_bytes());
    let hash = fold(hash, &paths.1.unwrap_or_default().to_le_bytes());
    fold(hash, bytes) & FINGERPRINT_MASK
}

/// One document's contribution to the generation digest, through one path.
fn path_digest(id_hash: u64, fingerprint: u64, path: u64) -> u64 {
    mix64(id_hash ^ fingerprint ^ path)
}

/// What one document adds to the generation digest: its contribution to each
/// path it names, which is what a load folds back to check the manifest.
fn document_contribution(id: &str, fingerprint: u64, paths: DocumentPaths) -> u64 {
    let id_hash = fold(FNV_OFFSET, id.as_bytes());
    named_paths(paths).fold(0u64, |digest, path| {
        digest.wrapping_add(path_digest(id_hash, fingerprint, path))
    })
}

/// The distinct paths a document is stored under, deduplicated as it yields
/// them: an edge that starts and ends in the same file names that file once.
fn named_paths(paths: DocumentPaths) -> impl Iterator<Item = u64> {
    let first = paths.0;
    let second = paths.1.filter(|path| Some(*path) != first);
    [first, second].into_iter().flatten()
}

/// The [`PATH_FIELD`] value naming `path`.
fn path_hash(path: &Path) -> u64 {
    fold(FNV_OFFSET, path.to_string_lossy().as_bytes()) & FINGERPRINT_MASK
}

/// The [`PATH_FIELD`] value naming the file a node id sits in.
fn node_id_path_hash(id: &str) -> Option<u64> {
    if let Some(path) = id.strip_prefix("file:") {
        return Some(path_hash(Path::new(path)));
    }
    let spelled = id.strip_prefix("symbol:")?;
    let mut fields = spelled.rsplitn(4, ':');
    let kind = fields.next()?;
    let end = fields.next()?;
    let start = fields.next()?;
    if kind.is_empty() || start.parse::<usize>().is_err() || end.parse::<usize>().is_err() {
        return None;
    }
    Some(path_hash(Path::new(fields.next()?)))
}

/// SplitMix64 finalizer: spreads a hash over the whole 64-bit range.
fn mix64(mut value: u64) -> u64 {
    value ^= value >> 30;
    value = value.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value ^= value >> 27;
    value = value.wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

/// Continue one FNV-1a fold with `bytes`.
fn fold(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// One walked graph document, as a save needs to know it.
struct RecordedDocument {
    /// FNV-1a over the document id.
    id_hash: u64,
    /// The content fingerprint, absent for a document the save carried over:
    /// the stored generation counts it, and this walk never saw its body.
    fingerprint: Option<u64>,
    /// The paths the document is stored under, as [`PATH_FIELD`] values.
    paths: DocumentPaths,
    /// Encoded body bytes, checked against [`MAX_STORE_BYTES`].
    bytes: u64,
    /// The id and encoded body to append, when the shard does not already hold
    /// exactly this content. The envelope around the body is built only once
    /// the save knows it appends the document: a full save walks every
    /// document and most of them stand still, so building one here would
    /// materialise a parse tree per document only to drop it again.
    written: Option<(String, Vec<u8>)>,
}

/// A document a save built and may append, with what decides whether it has to.
struct PendingWrite {
    /// The paths it is stored under, as [`PATH_FIELD`] values.
    paths: DocumentPaths,
    /// The fingerprint of the body it carries.
    fingerprint: Option<u64>,
    /// The id and encoded body to append.
    document: (String, Vec<u8>),
}

/// Write one edge's document id, with `ordinal`'s suffix, into `buffer`.
fn push_edge_document_id(buffer: &mut String, edge: &GraphEdge, ordinal: u32) {
    buffer.push_str(EDGE_DOC_PREFIX);
    buffer.push_str(edge.from.as_str());
    buffer.push('|');
    buffer.push_str(edge.kind.as_str());
    buffer.push('|');
    buffer.push_str(edge.to.as_str());
    if ordinal > 0 {
        buffer.push('#');
        buffer.push_str(&ordinal.to_string());
    }
}

/// The same id [`push_edge_document_id`] writes, as the hash a walk keys its
/// ordinals by, without building the string.
fn edge_document_id_hash(edge: &GraphEdge, ordinal: u32) -> u64 {
    let mut hash = fold(FNV_OFFSET, EDGE_DOC_PREFIX.as_bytes());
    hash = fold(hash, edge.from.as_str().as_bytes());
    hash = fold(hash, b"|");
    hash = fold(hash, edge.kind.as_str().as_bytes());
    hash = fold(hash, b"|");
    hash = fold(hash, edge.to.as_str().as_bytes());
    if ordinal > 0 {
        hash = fold(hash, b"#");
        hash = fold(hash, ordinal.to_string().as_bytes());
    }
    hash
}

/// Fingerprint one document, remember it, and encode the body when the
/// generation the shard holds does not already carry exactly that content.
fn record_document(
    id: &str,
    stored: Option<&FxHashMap<u64, u64>>,
    unchanged: bool,
    paths: DocumentPaths,
    encode: impl FnOnce() -> serde_json::Result<Vec<u8>>,
) -> Result<RecordedDocument, StoreError> {
    let id_hash = fold(FNV_OFFSET, id.as_bytes());
    if unchanged {
        return Ok(RecordedDocument {
            id_hash,
            fingerprint: None,
            paths,
            bytes: 0,
            written: None,
        });
    }
    let bytes = encode()?;
    let fingerprint = content_fingerprint(paths, &bytes);
    let encoded_bytes = bytes.len() as u64;
    // The table is keyed by the id hash computed above, so this asks the shard
    // what it holds for this very document without a string compare.
    let written = if stored.and_then(|stored| stored.get(&id_hash).copied()) == Some(fingerprint) {
        None
    } else {
        Some((id.to_owned(), bytes))
    };
    Ok(RecordedDocument {
        id_hash,
        fingerprint: Some(fingerprint),
        paths,
        bytes: encoded_bytes,
        written,
    })
}

/// The document a save appends: the body under the doc-values envelope.
fn document_envelope(
    fingerprint: u64,
    paths: DocumentPaths,
    body: &[u8],
) -> Result<Value, StoreError> {
    let mut envelope = serde_json::Map::with_capacity(4);
    envelope.insert(FINGERPRINT_FIELD.to_owned(), Value::from(fingerprint));
    if let Some(path) = paths.0 {
        envelope.insert(PATH_FIELD.to_owned(), Value::from(path));
    }
    if let Some(path) = paths.1 {
        envelope.insert(TARGET_PATH_FIELD.to_owned(), Value::from(path));
    }
    envelope.insert(BODY_FIELD.to_owned(), serde_json::from_slice(body)?);
    Ok(Value::Object(envelope))
}

/// The integer a doc-values numeric column stores, decoded.
fn decode_number(bits: i64) -> u64 {
    f64::from_bits(bits as u64) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{EdgeKind, EvidenceClass, GraphEdge, GraphNode, NodeId, NodeKind};
    use crate::resolution::{SymbolId, SymbolKind};
    use crate::syntax::SourceRange;
    use tempfile::tempdir;

    fn graph_fixture(workspace: WorkspaceId) -> CodeGraph {
        let path = PathBuf::from("src/main.rs");
        let file = NodeId::file(&path);
        let symbol_id = SymbolId {
            workspace_id: workspace,
            path: path.clone(),
            start_byte: 0,
            end_byte: 12,
            kind: SymbolKind::Function,
        };
        let symbol = NodeId::symbol(&symbol_id);
        let snapshot = GraphSnapshot {
            workspace_id: workspace.to_string(),
            nodes: vec![
                GraphNode {
                    id: file.clone(),
                    kind: NodeKind::File,
                    name: "src/main.rs".to_owned(),
                    path: path.clone(),
                    range: None,
                },
                GraphNode {
                    id: symbol.clone(),
                    kind: NodeKind::Symbol(SymbolKind::Function),
                    name: "main".to_owned(),
                    path,
                    range: Some(SourceRange {
                        start_byte: 0,
                        end_byte: 12,
                    }),
                },
            ],
            edges: vec![GraphEdge {
                from: file,
                to: symbol,
                kind: EdgeKind::Contains,
                class: EvidenceClass::Extracted,
                references: Vec::new(),
            }],
            coverage: GraphCoverage {
                symbols: 1,
                files: 1,
                edges: 1,
                ..GraphCoverage::default()
            },
            source_digest: String::new(),
            metadata: BTreeMap::new(),
        };
        CodeGraph::from_snapshot(snapshot).expect("graph snapshot")
    }

    #[test]
    fn round_trips_enrichment_metadata() {
        let directory = tempdir().expect("temp dir");
        let workspace = WorkspaceId::new();
        let store = GraphStore::new(directory.path(), workspace);
        let graph = graph_fixture(workspace);
        let mut metadata = BTreeMap::new();
        metadata.insert("scip_digest".to_owned(), "abc".to_owned());
        metadata.insert("symbol_types".to_owned(), "{}".to_owned());
        store
            .save_with_digest_and_metadata(&graph, "digest", &metadata)
            .expect("save");
        let (_, digest, loaded) = store.load_with_metadata().expect("load").expect("present");
        assert_eq!(digest, "digest");
        assert_eq!(loaded, metadata);
    }

    #[test]
    fn round_trips_the_graph_through_its_documents() {
        let directory = tempdir().expect("temp dir");
        let workspace = WorkspaceId::new();
        let store = GraphStore::new(directory.path(), workspace);

        assert!(store.load().expect("empty").is_none());
        store.save(&graph_fixture(workspace)).expect("save");
        let loaded = store.load().expect("load").expect("graph");
        assert_eq!(loaded.workspace_id(), workspace);
        assert_eq!(loaded.nodes().count(), 2);
        assert_eq!(loaded.edges().len(), 1);

        // The generation survives a reopen: it is segments and a manifest, not
        // a process.
        drop(store);
        let reopened = GraphStore::new(directory.path(), workspace);
        assert_eq!(
            reopened
                .load()
                .expect("reopen")
                .expect("graph")
                .nodes()
                .count(),
            2
        );
    }

    /// The point of the store: a save writes what changed, not the graph.
    #[test]
    fn a_save_appends_only_the_documents_that_changed() {
        let directory = tempdir().expect("temp dir");
        let workspace = WorkspaceId::new();
        let store = GraphStore::new(directory.path(), workspace);
        store.save(&graph_fixture(workspace)).expect("save");

        let shard = Shard::open(store.shard_dir()).expect("shard");
        let before = shard.snapshot();
        let file_doc = format!("{NODE_DOC_PREFIX}file:src/main.rs");
        let symbol_doc = graph_fixture(workspace)
            .nodes()
            .map(|node| format!("{NODE_DOC_PREFIX}{}", node.id.as_str()))
            .find(|id| *id != file_doc)
            .expect("the declaration document");
        let symbol_seq = before
            .doc(&symbol_doc)
            .expect("read")
            .expect("present")
            .seq_no;
        let generation = before.generation();
        drop(shard);

        // A save of an unchanged graph writes nothing at all: every document's
        // fingerprint matches the one the manifest already records.
        store.save(&graph_fixture(workspace)).expect("a no-op save");
        let shard = Shard::open(store.shard_dir()).expect("shard");
        assert_eq!(
            shard.snapshot().generation(),
            generation,
            "an unchanged graph appends no document and no manifest"
        );
        drop(shard);

        // Rename the file node: only that document is rewritten.
        let mut snapshot = graph_fixture(workspace).to_snapshot();
        snapshot.nodes[0].name = "src/renamed.rs".to_owned();
        let renamed = CodeGraph::from_snapshot(snapshot).expect("a valid rename");
        store.save(&renamed).expect("second save");

        let shard = Shard::open(store.shard_dir()).expect("shard");
        let after = shard.snapshot();
        let after_symbol_seq = after
            .doc(&symbol_doc)
            .expect("read")
            .expect("present")
            .seq_no;
        assert_eq!(
            after_symbol_seq, symbol_seq,
            "an unchanged document keeps the copy already on disk"
        );
        let after_file_seq = after.doc(&file_doc).expect("read").expect("present").seq_no;
        assert!(
            after_file_seq > symbol_seq,
            "the renamed document is the one that was rewritten"
        );
        assert!(
            after.generation() > generation,
            "a changed document is appended as a new segment"
        );
        drop(shard);

        let loaded = store.load().expect("load").expect("graph");
        assert!(
            loaded.nodes().any(|node| node.name == "src/renamed.rs"),
            "the load answers with the renamed graph"
        );
    }

    #[test]
    fn a_full_save_keeps_the_copies_it_holds_and_drops_a_stray_document() {
        let directory = tempdir().expect("temp dir");
        let workspace = WorkspaceId::new();
        let store = GraphStore::new(directory.path(), workspace);
        store.save(&graph_fixture(workspace)).expect("save");

        let shard = Shard::open(store.shard_dir()).expect("shard");
        let before = shard.snapshot();
        let file_doc = format!("{NODE_DOC_PREFIX}file:src/main.rs");
        let kept_seq = before
            .doc(&file_doc)
            .expect("read")
            .expect("present")
            .seq_no;
        drop(shard);

        let ghost = format!("{NODE_DOC_PREFIX}ghost:src/ghost.rs");
        Shard::open(store.shard_dir())
            .expect("shard")
            .append(vec![(
                ghost.clone(),
                serde_json::json!({
                    FINGERPRINT_FIELD: 1234,
                    PATH_FIELD: path_hash(Path::new("src/ghost.rs")),
                    BODY_FIELD: { "name": "ghost" },
                }),
            )])
            .expect("append");
        store.save(&graph_fixture(workspace)).expect("full save");

        let shard = Shard::open(store.shard_dir()).expect("shard");
        let after = shard.snapshot();
        assert_eq!(
            after.doc(&file_doc).expect("read").expect("present").seq_no,
            kept_seq,
            "a document the shard already holds byte for byte is not appended again"
        );
        assert!(
            after.doc(&ghost).expect("read").is_none(),
            "the generation that replaced the published one drops what it does not hold"
        );
        drop(shard);

        let loaded = store.load().expect("load").expect("graph");
        assert_eq!(
            loaded.nodes().count(),
            graph_fixture(workspace).nodes().count(),
            "the graph the full save published reads back whole"
        );
    }

    #[test]
    fn a_dropped_document_is_tombstoned_and_leaves_the_graph() {
        let directory = tempdir().expect("temp dir");
        let workspace = WorkspaceId::new();
        let store = GraphStore::new(directory.path(), workspace);
        store.save(&graph_fixture(workspace)).expect("save");

        let mut snapshot = graph_fixture(workspace).to_snapshot();
        snapshot.nodes.retain(|node| node.kind == NodeKind::File);
        snapshot.edges.clear();
        snapshot.coverage.symbols = 0;
        snapshot.coverage.edges = 0;
        let smaller = CodeGraph::from_snapshot(snapshot).expect("a smaller graph");
        store.save(&smaller).expect("second save");

        let loaded = store.load().expect("load").expect("graph");
        assert_eq!(loaded.nodes().count(), 1);
        assert_eq!(loaded.edges().len(), 0);
    }

    /// A graph over two files, with the declaration of `src/a.rs` at
    /// `a_start..a_end`.
    fn two_file_snapshot(workspace: WorkspaceId, a_start: usize, a_end: usize) -> GraphSnapshot {
        let a_path = PathBuf::from("src/a.rs");
        let b_path = PathBuf::from("src/b.rs");
        let a_file = NodeId::file(&a_path);
        let b_file = NodeId::file(&b_path);
        let a_symbol = NodeId::symbol(&SymbolId {
            workspace_id: workspace,
            path: a_path.clone(),
            start_byte: a_start,
            end_byte: a_end,
            kind: SymbolKind::Function,
        });
        let b_symbol = NodeId::symbol(&SymbolId {
            workspace_id: workspace,
            path: b_path.clone(),
            start_byte: 0,
            end_byte: 9,
            kind: SymbolKind::Function,
        });
        let edge = |from: &NodeId, to: &NodeId, kind: EdgeKind| GraphEdge {
            from: from.clone(),
            to: to.clone(),
            kind,
            class: EvidenceClass::Extracted,
            references: Vec::new(),
        };
        let node =
            |id: &NodeId, name: &str, path: &PathBuf, range: Option<(usize, usize)>| GraphNode {
                id: id.clone(),
                kind: if range.is_none() {
                    NodeKind::File
                } else {
                    NodeKind::Symbol(SymbolKind::Function)
                },
                name: name.to_owned(),
                path: path.clone(),
                range: range.map(|(start_byte, end_byte)| SourceRange {
                    start_byte,
                    end_byte,
                }),
            };
        GraphSnapshot {
            workspace_id: workspace.to_string(),
            nodes: vec![
                node(&a_file, "src/a.rs", &a_path, None),
                node(&a_symbol, "alpha", &a_path, Some((a_start, a_end))),
                node(&b_file, "src/b.rs", &b_path, None),
                node(&b_symbol, "beta", &b_path, Some((0, 9))),
            ],
            edges: vec![
                edge(&a_file, &a_symbol, EdgeKind::Contains),
                edge(&b_file, &b_symbol, EdgeKind::Contains),
                edge(&b_symbol, &a_symbol, EdgeKind::Imports),
            ],
            coverage: GraphCoverage {
                symbols: 2,
                files: 2,
                edges: 3,
                ..GraphCoverage::default()
            },
            source_digest: String::new(),
            metadata: BTreeMap::new(),
        }
    }

    /// The documents that belong to `src/b.rs` alone, with the sequence number
    /// that published them: what an incremental save must leave untouched.
    fn documents_of_b(store: &GraphStore) -> Vec<(String, u64)> {
        let shard = Shard::open(store.shard_dir()).expect("shard");
        let snapshot = shard.snapshot();
        let mut documents: Vec<(String, u64)> = snapshot
            .versions()
            .iter()
            .filter(|(id, _)| id.contains("src/b.rs") && !id.contains("src/a.rs"))
            .map(|(id, (seq_no, _))| (id.clone(), *seq_no))
            .collect();
        documents.sort();
        documents
    }

    #[test]
    fn an_incremental_save_extends_the_generation_it_publishes() {
        let directory = tempdir().expect("temp dir");
        let workspace = WorkspaceId::new();
        let store = GraphStore::new(directory.path(), workspace);
        let first = CodeGraph::from_snapshot(two_file_snapshot(workspace, 0, 12)).expect("graph");
        store.save(&first).expect("save");
        let stored_b = documents_of_b(&store);
        assert_eq!(
            stored_b.len(),
            3,
            "a file, its declaration, its contains edge"
        );

        let unchanged: BTreeSet<PathBuf> = [PathBuf::from("src/b.rs")].into_iter().collect();
        let second = CodeGraph::from_snapshot(two_file_snapshot(workspace, 20, 32)).expect("graph");
        store
            .save_incremental(&second, "digest-2", &BTreeMap::new(), &unchanged)
            .expect("incremental save");

        assert_eq!(
            documents_of_b(&store),
            stored_b,
            "a document behind an unchanged path keeps the copy already on disk"
        );
        let loaded = store.load().expect("load").expect("graph");
        assert_eq!(loaded.nodes().count(), 4);
        assert_eq!(loaded.edges().len(), 3);
        let ranges: Vec<Option<(usize, usize)>> = loaded
            .nodes()
            .filter(|node| node.name != "src/a.rs" && node.name != "src/b.rs")
            .map(|node| node.range.map(|range| (range.start_byte, range.end_byte)))
            .collect();
        assert!(
            ranges.contains(&Some((20, 32))),
            "the moved declaration is published: {ranges:?}"
        );
        assert!(
            !ranges.contains(&Some((0, 12))),
            "the declaration it replaced is gone: {ranges:?}"
        );
    }

    /// Wait until no merge pass is still running for `shard_dir`.
    fn drain_merges(shard_dir: &Path) {
        for _ in 0..4000 {
            let pending = SCHEDULED_MERGES
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .contains(shard_dir);
            if !pending {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("a background merge did not finish");
    }

    /// A merge publishes a generation of its own, so the side-car a save wrote
    /// names the pre-merge one. The pass has to carry it forward: a side-car
    /// naming an older generation falls back to decoding the manifest document
    /// out of the shard, in every load and every save that extends it.
    #[test]
    fn a_merge_points_the_side_car_at_the_generation_it_published() {
        let directory = tempdir().expect("temp dir");
        let workspace = WorkspaceId::new();
        let store = GraphStore::new(directory.path(), workspace);
        let shard_dir = store.shard_dir();
        for round in 0..3 {
            let graph =
                CodeGraph::from_snapshot(two_file_snapshot(workspace, round * 12, round * 12 + 12))
                    .expect("graph");
            store.save(&graph).expect("save");
        }
        let saved = Shard::open(&shard_dir)
            .expect("shard")
            .snapshot()
            .generation();
        assert!(read_sidecar(&store.workspace_dir(), saved).is_some());

        Shard::open(&shard_dir)
            .expect("shard")
            .append(vec![("d".to_owned(), serde_json::json!({ "t": 1 }))])
            .expect("append");
        let bumped = Shard::open(&shard_dir)
            .expect("shard")
            .snapshot()
            .generation();
        assert!(bumped > saved, "an append publishes a generation");
        assert!(
            read_sidecar(&store.workspace_dir(), bumped).is_none(),
            "the side-car is behind the shard"
        );

        merge_pass_locked(&store.workspace_dir(), &shard_dir).expect("merge");
        let merged = Shard::open(&shard_dir)
            .expect("shard")
            .snapshot()
            .generation();
        assert!(
            read_sidecar(&store.workspace_dir(), merged).is_some(),
            "the pass names the generation the shard stands at when it returns"
        );
    }

    /// A save hands the merge pass to the background: the shard is complete
    /// and loadable the moment the save returns, and the pass folds the segments
    /// and names the generation it published when it finishes.
    #[test]
    fn a_save_schedules_the_merge_pass_behind_the_generation() {
        let directory = tempdir().expect("temp dir");
        let workspace = WorkspaceId::new();
        let store = GraphStore::new(directory.path(), workspace);
        let shard_dir = store.shard_dir();
        let mut graph = None;
        for round in 0..5 {
            let saved =
                CodeGraph::from_snapshot(two_file_snapshot(workspace, round * 12, round * 12 + 12))
                    .expect("graph");
            store.save(&saved).expect("save");
            graph = Some(saved);
        }
        // The merge is somebody else's job now, and nothing a load needs waited
        // for it: the generation is complete with every segment it holds.
        let loaded = store.load().expect("load");
        assert_eq!(
            loaded.map(|graph| graph.nodes().count()),
            graph.as_ref().map(|graph| graph.nodes().count()),
            "a save publishes a generation a load can read without the merge"
        );

        drain_merges(&shard_dir);
        let snapshot = Shard::open(&shard_dir).expect("shard").snapshot();
        assert!(
            snapshot.segments().len() <= 2,
            "the pass folds the segments five saves left: {} segments",
            snapshot.segments().len()
        );
        assert!(
            read_sidecar(&store.workspace_dir(), snapshot.generation()).is_some(),
            "the pass names the generation it published"
        );
    }

    /// A stored copy that carries no [`PATH_FIELD`] is invisible to the lookup a
    /// delta does, so the delta cannot account for it. It must not be trusted to
    /// add up: the save publishes the whole graph, which is the only way the copy
    /// it could not see leaves the generation.
    #[test]
    fn a_copy_without_its_path_column_publishes_the_whole_graph() {
        let directory = tempdir().expect("temp dir");
        let workspace = WorkspaceId::new();
        let store = GraphStore::new(directory.path(), workspace);
        let first = CodeGraph::from_snapshot(two_file_snapshot(workspace, 0, 12)).expect("graph");
        store.save(&first).expect("save");

        let stale_id = format!(
            "{NODE_DOC_PREFIX}{}",
            NodeId::symbol(&SymbolId {
                workspace_id: workspace,
                path: PathBuf::from("src/a.rs"),
                start_byte: 0,
                end_byte: 12,
                kind: SymbolKind::Function,
            })
            .as_str()
        );
        let shard = Shard::open(store.shard_dir()).expect("shard");
        let mut source = shard
            .snapshot()
            .live_documents()
            .expect("documents")
            .into_iter()
            .find(|doc| doc.id == stale_id)
            .expect("the stored declaration")
            .source;
        source.as_object_mut().expect("envelope").remove(PATH_FIELD);
        shard
            .append(vec![(stale_id.clone(), source)])
            .expect("append");
        let snapshot = shard.snapshot();
        let generation = snapshot.generation();
        let manifest = read_manifest(&snapshot)
            .expect("manifest")
            .expect("published manifest");
        write_sidecar(directory.path(), generation, &manifest).expect("side-car");
        store
            .load()
            .expect("load")
            .expect("the generation it published");

        let unchanged: BTreeSet<PathBuf> = [PathBuf::from("src/b.rs")].into_iter().collect();
        let second = CodeGraph::from_snapshot(two_file_snapshot(workspace, 20, 32)).expect("graph");
        store
            .save_incremental(&second, "digest-2", &BTreeMap::new(), &unchanged)
            .expect("incremental save");

        let snapshot = Shard::open(store.shard_dir()).expect("shard").snapshot();
        assert!(
            store.load().expect("load").is_some(),
            "the whole save publishes a generation the loader accepts"
        );
        assert!(
            !snapshot.versions().contains_key(&stale_id),
            "the copy no path lookup can find is tombstoned by the whole save"
        );
        assert_eq!(
            snapshot.versions().len(),
            1 + 4 + 3,
            "the manifest and the four nodes and three edges of the new graph"
        );
    }

    /// The fingerprint covers the paths a copy is stored under, so a copy an
    /// older build wrote - one taken over the body alone - never reads as the
    /// current document and is rewritten with its columns instead of answering
    /// as current from a row no path lookup can find.
    #[test]
    fn a_copy_fingerprinted_before_the_path_columns_is_not_current() {
        let body = br#"{"name":"alpha"}"#;
        let paths = (Some(7), None);
        assert_ne!(
            content_fingerprint(paths, body),
            fold(FNV_OFFSET, body) & FINGERPRINT_MASK,
            "a body-only fingerprint is not the fingerprint of the paths and body"
        );
        assert_ne!(
            content_fingerprint((Some(7), None), body),
            content_fingerprint((Some(8), None), body),
            "a copy that names another path is another document"
        );
    }

    /// The ordinal walk keys every edge by the hash of the id the document
    /// write will name, so the two must agree: an edge that folds a different
    /// number here and in the body would lose its document on a re-save.
    #[test]
    fn an_edge_document_id_hashes_like_the_id_it_names() {
        let workspace = WorkspaceId::new();
        for edge in graph_fixture(workspace).edges() {
            for ordinal in [0, 1, 7, u32::MAX] {
                let mut id = String::new();
                push_edge_document_id(&mut id, edge, ordinal);
                assert_eq!(
                    edge_document_id_hash(edge, ordinal),
                    fold(FNV_OFFSET, id.as_bytes()),
                    "the hash of {id} is the hash the walk keys it by"
                );
            }
        }
    }

    /// A graph of `count` files. Bodies are padded past the merge policy's 5 MiB
    /// tier floor, so the segment that holds them is not folded together with
    /// the small tombstone segments a drop publishes.
    fn files_fixture(workspace: WorkspaceId, count: usize) -> CodeGraph {
        const PAD: usize = 2 * 1024 * 1024;
        // Filler that compresses badly: a run of one character would shrink the
        // segment back under the tier floor.
        fn filler(seed: u64, len: usize) -> String {
            let mut state = seed | 1;
            let mut text = String::with_capacity(len);
            for _ in 0..len {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                text.push((b'a' + (state % 26) as u8) as char);
            }
            text
        }
        let mut nodes = Vec::new();
        let mut edges = Vec::new();
        for i in 0..count {
            let path = PathBuf::from(format!("src/f{i}.rs"));
            let file = NodeId::file(&path);
            let symbol_id = SymbolId {
                workspace_id: workspace,
                path: path.clone(),
                start_byte: 0,
                end_byte: 12,
                kind: SymbolKind::Function,
            };
            let symbol = NodeId::symbol(&symbol_id);
            nodes.push(GraphNode {
                id: file.clone(),
                kind: NodeKind::File,
                name: format!("src/f{i}.rs{}", filler(i as u64 + 1, PAD)),
                path: path.clone(),
                range: None,
            });
            nodes.push(GraphNode {
                id: symbol.clone(),
                kind: NodeKind::Symbol(SymbolKind::Function),
                name: format!("f{i}"),
                path,
                range: Some(SourceRange {
                    start_byte: 0,
                    end_byte: 12,
                }),
            });
            edges.push(GraphEdge {
                from: file,
                to: symbol,
                kind: EdgeKind::Contains,
                class: EvidenceClass::Extracted,
                references: Vec::new(),
            });
        }
        CodeGraph::from_snapshot(GraphSnapshot {
            workspace_id: workspace.to_string(),
            nodes,
            edges,
            coverage: GraphCoverage {
                symbols: count,
                files: count,
                edges: count,
                ..GraphCoverage::default()
            },
            source_digest: String::new(),
            metadata: BTreeMap::new(),
        })
        .expect("graph snapshot")
    }

    /// A full save appends a whole copy of the graph, so a generation can hold
    /// two or three of them. A load decodes every live segment, so the store
    /// folds a generation that holds more than one copy back into one segment.
    #[test]
    fn a_generation_that_holds_a_second_copy_is_folded_back_into_one_segment() {
        let directory = tempdir().expect("temp dir");
        let mut config = ShardConfig::default();
        // Keep the size-tiered policy out of this test: the compaction under
        // test is the graph store's own rule, not a tier merge.
        config.merge_policy.min_merge_count = 100;
        let shard = Shard::open_with(directory.path(), config).expect("shard");

        for tag in ["a", "b", "c"] {
            // Each pass rewrites every document, so each appends a full copy of
            // the generation to the one before it.
            let docs: Vec<(String, Value)> = (0..200)
                .map(|index| (format!("d{index}"), serde_json::json!({ "t": tag })))
                .collect();
            shard.append(docs).expect("append");
            compact_duplicate_copies(&shard).expect("compaction");
        }

        let snapshot = shard.snapshot();
        assert_eq!(
            snapshot.segments().len(),
            1,
            "three copies of one graph must not stay three segments"
        );
        assert_eq!(snapshot.live_docs(), 200);
        let docs = shard.snapshot().live_documents().expect("live documents");
        let newest = docs.iter().find(|doc| doc.id == "d7").expect("document d7");
        assert_eq!(
            newest.source,
            serde_json::json!({ "t": "c" }),
            "the newest copy wins"
        );
    }

    /// A save compacts the shard, and compaction folds the segments that carry
    /// the tombstones into one output. The drops have to survive that fold.
    #[test]
    fn a_dropped_document_stays_dropped_across_compaction_and_a_reopen() {
        let directory = tempdir().expect("temp dir");
        let workspace = WorkspaceId::new();
        let store = GraphStore::new(directory.path(), workspace);

        store.save(&files_fixture(workspace, 6)).expect("save");
        for remaining in (2..6).rev() {
            store
                .save(&files_fixture(workspace, remaining))
                .expect("save");
        }

        drop(store);
        let reopened = GraphStore::new(directory.path(), workspace);
        let loaded = reopened.load().expect("reopen").expect("graph");
        let mut kept: Vec<String> = loaded
            .nodes()
            .map(|node| node.id.as_str().to_owned())
            .collect();
        kept.sort();
        let mut expected: Vec<String> = files_fixture(workspace, 2)
            .nodes()
            .map(|node| node.id.as_str().to_owned())
            .collect();
        expected.sort();
        assert_eq!(
            kept, expected,
            "the folded tombstone segments still hide the documents they deleted"
        );
    }

    /// The typed read is handed every row of a segment, the manifest's
    /// included, and the manifest's body is null rather than a node or an edge.
    /// Reading it as one refused the whole generation, so it declines instead.
    #[test]
    fn a_row_that_is_not_a_graph_document_has_no_body_to_decode() {
        assert!(
            decode_document_body("manifest", "null")
                .expect("the manifest is not a body")
                .is_none(),
            "the manifest row carries no node or edge",
        );
        let workspace = WorkspaceId::new();
        let node = graph_fixture(workspace)
            .nodes()
            .next()
            .expect("a node")
            .clone();
        let document = format!("{NODE_DOC_PREFIX}{}", node.id.as_str());
        let decoded = decode_document_body(&document, &serde_json::to_string(&node).unwrap())
            .expect("a node body decodes")
            .expect("a node row is a graph document");
        assert!(matches!(decoded, StoredObject::Node(found) if found == node));

        let error = match decode_document_body(&document, "{\"name\":\"tampered\"}") {
            Ok(_) => panic!("a body that is not its document is not decoded"),
            Err(error) => error,
        };
        assert!(
            matches!(&error, StorageError::CorruptSection { reason, .. }
                if reason.contains("unreadable body")),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn a_manifest_that_disagrees_with_its_documents_is_not_served() {
        let directory = tempdir().expect("temp dir");
        let workspace = WorkspaceId::new();
        let store = GraphStore::new(directory.path(), workspace);
        store.save(&graph_fixture(workspace)).expect("save");

        // A body that no longer matches the fingerprint the generation recorded
        // is a generation a load must refuse, not one it may answer from.
        let shard = Shard::open(store.shard_dir()).expect("shard");
        let manifest = read_manifest(&shard.snapshot())
            .expect("manifest")
            .expect("present");
        drop(shard);
        let file_doc = format!("{NODE_DOC_PREFIX}file:src/main.rs");
        assert_eq!(
            manifest.document_count, 3,
            "two nodes and one edge, the manifest excluded"
        );
        let shard = Shard::open(store.shard_dir()).expect("shard");
        shard
            .append(vec![(
                file_doc,
                serde_json::json!({ "f": 0u64, "b": { "name": "tampered" } }),
            )])
            .expect("append a body the generation did not record");
        drop(shard);

        let error = store.load().expect_err("the generation is not trustworthy");
        assert!(
            matches!(&error, StoreError::Corrupt(message) if message.contains("fingerprint")),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn a_generation_from_an_earlier_schema_is_read_and_replaced() {
        let directory = tempdir().expect("temp dir");
        let workspace = WorkspaceId::new();
        let store = GraphStore::new(directory.path(), workspace);
        store.save(&graph_fixture(workspace)).expect("save");

        let mut earlier = serde_json::to_value(StoredGraphManifest {
            schema_version: 1,
            workspace_id: workspace.to_string(),
            source_digest: String::new(),
            metadata: BTreeMap::new(),
            coverage: GraphCoverage {
                symbols: 1,
                files: 1,
                edges: 1,
                ..GraphCoverage::default()
            },
            document_count: 3,
            graph_digest: 0,
            paths: BTreeMap::new(),
            files: Vec::new(),
        })
        .expect("manifest");
        earlier
            .as_object_mut()
            .expect("a manifest object")
            .remove("files");
        let shard = Shard::open(store.shard_dir()).expect("shard");
        shard
            .append(vec![(GRAPH_MANIFEST_DOC.to_owned(), earlier)])
            .expect("append an earlier schema's manifest");
        drop(shard);

        // Its digest is not this schema's digest, so it is not served - but the
        // load names the schema rather than calling the manifest corrupt.
        let error = store.load().expect_err("an earlier schema is not served");
        assert!(
            matches!(&error, StoreError::Schema { found: 1, .. }),
            "unexpected error: {error}"
        );

        // And the save that follows replaces it instead of being wedged behind
        // it, so the store converges on a generation this binary reads.
        store
            .save(&graph_fixture(workspace))
            .expect("save over an earlier schema");
        let loaded = store.load().expect("load").expect("graph");
        assert_eq!(loaded.nodes().count(), 2);
    }

    #[test]
    fn a_save_replaces_a_manifest_it_cannot_read() {
        let directory = tempdir().expect("temp dir");
        let workspace = WorkspaceId::new();
        let store = GraphStore::new(directory.path(), workspace);
        store.save(&graph_fixture(workspace)).expect("save");

        let shard = Shard::open(store.shard_dir()).expect("shard");
        shard
            .append(vec![(
                GRAPH_MANIFEST_DOC.to_owned(),
                serde_json::json!({ "schema_version": 1 }),
            )])
            .expect("append a manifest this build cannot read");
        drop(shard);

        store
            .save(&graph_fixture(workspace))
            .expect("save over a manifest it cannot read");
        let loaded = store.load().expect("load").expect("graph");
        assert_eq!(loaded.nodes().count(), 2);
    }

    #[test]
    fn a_rebuild_replaces_the_generation_instead_of_layering_on_it() {
        let directory = tempdir().expect("temp dir");
        let workspace = WorkspaceId::new();
        let store = GraphStore::new(directory.path(), workspace);
        store.save(&graph_fixture(workspace)).expect("save");
        assert!(store.load().expect("load").is_some());

        store.remove().expect("remove");
        assert!(store.load().expect("empty load").is_none());
        assert!(!store.shard_dir().exists(), "the shard directory is gone");
        // A second remove on an already empty directory is not an error.
        store.remove().expect("idempotent remove");

        store.save(&graph_fixture(workspace)).expect("save again");
        assert_eq!(
            store.load().expect("load").expect("graph").nodes().count(),
            2,
            "a removed generation is rebuilt from scratch"
        );
    }

    /// A save queues its merge pass on another thread, so the pass can reach
    /// the store after a remove already dropped the generations it was queued
    /// for. It has to find nothing rather than open a shard into the removed
    /// path and hand the rebuild an empty generation beside it.
    #[test]
    fn a_queued_merge_pass_does_not_rebuild_a_removed_shard() {
        let directory = tempdir().expect("temp dir");
        let workspace = WorkspaceId::new();
        let store = GraphStore::new(directory.path(), workspace);
        store.save(&graph_fixture(workspace)).expect("save");
        drain_merges(&store.shard_dir());

        store.remove().expect("remove");
        assert!(!store.shard_dir().exists());

        merge_pass_locked(&store.workspace_dir(), &store.shard_dir()).expect("merge pass");
        assert!(
            !store.shard_dir().exists(),
            "a merge pass leaves a removed shard removed"
        );
        assert!(store.load().expect("load").is_none());

        store.save(&graph_fixture(workspace)).expect("save again");
        assert_eq!(
            store.load().expect("load").expect("graph").nodes().count(),
            2
        );
    }

    #[test]
    fn the_store_and_the_shard_stay_untracked() {
        let directory = tempdir().expect("temp dir");
        let workspace = WorkspaceId::new();
        let root = directory.path().join(".codel").join("store");
        let store = GraphStore::new(&root, workspace);
        store.save(&graph_fixture(workspace)).expect("save");

        assert_eq!(
            fs::read_to_string(root.join(crate::store::GITIGNORE)).expect("the ignore file"),
            crate::store::IGNORE_EVERYTHING
        );
        // The rule is a prefix `*`, so the workspace directory below the root is
        // covered by it rather than by a second file of its own.
        assert!(!store.workspace_dir().join(crate::store::GITIGNORE).exists());
        assert!(!store.shard_dir().join(crate::store::GITIGNORE).exists());
    }

    #[test]
    fn another_workspace_cannot_write_or_read_this_one() {
        let directory = tempdir().expect("temp dir");
        let workspace = WorkspaceId::new();
        let other = WorkspaceId::new();
        let store = GraphStore::new(directory.path(), workspace);
        store.save(&graph_fixture(workspace)).expect("save");

        let foreign = GraphStore::new(directory.path(), other);
        let error = foreign
            .save(&graph_fixture(workspace))
            .expect_err("workspace mismatch");
        assert!(matches!(error, StoreError::WorkspaceMismatch { .. }));
    }

    #[test]
    fn a_legacy_generation_is_read_and_migrated() {
        let directory = tempdir().expect("temp dir");
        let workspace = WorkspaceId::new();
        let store = GraphStore::new(directory.path(), workspace);
        fs::create_dir_all(store.workspace_dir()).expect("workspace dir");

        let snapshot = graph_fixture(workspace).to_snapshot();
        let payload = serde_json::to_vec(&snapshot).expect("payload");
        let envelope = LegacyGraphEnvelope {
            schema_version: STORE_SCHEMA_VERSION,
            checksum: hex_digest(&payload),
            snapshot,
        };
        fs::write(
            store.workspace_dir().join(LEGACY_GRAPH_FILE),
            serde_json::to_vec(&envelope).expect("envelope"),
        )
        .expect("the legacy generation");

        let loaded = store.load().expect("legacy load").expect("graph");
        assert_eq!(loaded.nodes().count(), 2);

        // The first save writes the shard and retires the file it read.
        store
            .save(&graph_fixture(workspace))
            .expect("migrating save");
        assert!(
            !store.workspace_dir().join(LEGACY_GRAPH_FILE).exists(),
            "the migrated file is not left behind to be read again"
        );
        assert_eq!(
            store.load().expect("load").expect("graph").nodes().count(),
            2,
            "the migrated generation answers from the shard"
        );
    }
}

#[cfg(test)]
mod scratch_stress {
    use super::*;
    use crate::graph::{EdgeKind, EvidenceClass, GraphEdge, GraphNode, NodeId, NodeKind};
    use crate::resolution::SymbolId;
    use crate::storage::shard::Shard;
    use tempfile::tempdir;

    fn graph(workspace: WorkspaceId, generation: usize) -> CodeGraph {
        let path = PathBuf::from("src/main.rs");
        let file = NodeId::file(&path);
        let mut nodes = vec![GraphNode {
            id: file.clone(),
            kind: NodeKind::File,
            name: "src/main.rs".to_owned(),
            path: path.clone(),
            range: None,
        }];
        let mut edges = Vec::new();
        // Each generation keeps a shifting subset of declarations.
        for n in 0..20usize {
            if (n + generation).is_multiple_of(3) {
                continue;
            }
            let id = NodeId::symbol(&SymbolId {
                workspace_id: workspace,
                path: path.clone(),
                start_byte: n,
                end_byte: n + 1,
                kind: crate::resolution::SymbolKind::Function,
            });
            nodes.push(GraphNode {
                id: id.clone(),
                kind: NodeKind::Symbol(crate::resolution::SymbolKind::Function),
                name: format!("f{n}"),
                path: path.clone(),
                range: None,
            });
            edges.push(GraphEdge {
                from: file.clone(),
                to: id,
                kind: EdgeKind::Contains,
                class: EvidenceClass::Extracted,
                references: Vec::new(),
            });
        }
        let coverage = GraphCoverage {
            symbols: nodes.len() - 1,
            files: 1,
            edges: edges.len(),
            ..GraphCoverage::default()
        };
        CodeGraph::from_snapshot(GraphSnapshot {
            workspace_id: workspace.to_string(),
            nodes,
            edges,
            coverage,
            source_digest: String::new(),
            metadata: BTreeMap::new(),
        })
        .expect("graph")
    }

    #[test]
    fn every_generation_is_a_whole_generation() {
        let directory = tempdir().expect("temp dir");
        let workspace = WorkspaceId::new();
        let store = GraphStore::new(directory.path(), workspace);
        for generation in 0..12 {
            let built = graph(workspace, generation);
            store
                .save_with_digest(&built, &format!("digest-{generation}"))
                .expect("save");
            let shard = Shard::open(store.shard_dir()).expect("shard");
            if generation % 4 == 3 {
                let ids: Vec<String> = shard
                    .snapshot()
                    .segments()
                    .iter()
                    .map(|meta| meta.id.clone())
                    .collect();
                if ids.len() > 1 {
                    shard.merge(&ids).expect("merge");
                }
            }
            let snapshot = shard.snapshot();
            let manifest = read_manifest(&snapshot)
                .expect("manifest")
                .expect("present");
            let live = snapshot.live_documents().expect("live");
            let graph_docs = live
                .iter()
                .filter(|doc| doc.id.starts_with("node:") || doc.id.starts_with("edge:"))
                .count();
            assert_eq!(
                graph_docs, manifest.document_count,
                "generation {generation}: shard holds {graph_docs} graph documents, the manifest names {}",
                manifest.document_count
            );
            drop(shard);
            store.load().expect("load").expect("graph");
        }
    }
}
