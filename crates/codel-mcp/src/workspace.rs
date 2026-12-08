//! Host context, MCP roots, and the lazy workspace index.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use codel::{
    CIncludeResolver, CIncludeSymbolResolver, CSharpReceiverResolver, CSharpResolver,
    CSharpSymbolResolver, CodeGraph, CppSymbolResolver, FileManifest, GoReceiverResolver,
    GoResolver, GoSymbolResolver, GrammarProvider, GraphStore, ImportEdge,
    JavaReceiverResolver, JavaResolver, JavaScriptResolver, JavaScriptSymbolResolver,
    JavaSymbolResolver, KotlinReceiverResolver, KotlinResolver, KotlinSymbolResolver,
    LanguageProvider, LanguageResolver, NodeId, PhpResolver, PhpSymbolResolver, PythonProvider,
    RelationFact, RubyResolver, RubySymbolResolver, RustProvider, ScalaReceiverResolver,
    ScalaResolver, ScalaSymbolResolver, ScanBudget, ScanLimits, ScopedSymbolEdge,
    SourceIndexReport, SourceIndexStatus, SymbolCandidateReport, SymbolResolver, SyntaxFactKind,
    TypeScriptProvider, TypeScriptReceiverResolver, WorkspaceDescriptor, WorkspaceEntryKind,
    WorkspaceFs, WorkspaceId, build_symbol_candidates,
    metadata_manifest_digest, scan_workspace,
};
use serde_json::Value;

/// One phase of a workspace build, timed on drop.
///
/// A vector search is answered from a build that runs scans, parsing, graph
/// assembly and a store write, and each of them can be the slow one on a given
/// checkout. `CODEL_TIMING=1` prints each phase's wall clock to stderr so a slow
/// build names its own cost instead of being guessed at.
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
                "codel-timing: {} {} ms",
                self.name,
                self.started.elapsed().as_millis()
            );
        }
    }
}

/// Identity and optional root supplied by the MCP host.
#[derive(Clone, Debug)]
pub struct HostContext {
    /// Host-owned checkout identity. Never derived from a path.
    pub workspace_id: WorkspaceId,
    /// Optional host-selected root. When absent, a single MCP root is used.
    pub root: Option<PathBuf>,
    /// Optional durable graph-store root.
    pub store_root: Option<PathBuf>,
}

/// One indexed workspace and its candidate graph.
#[derive(Debug)]
pub struct WorkspaceGraph {
    /// Canonical workspace descriptor.
    pub descriptor: WorkspaceDescriptor,
    /// Built graph.
    pub graph: CodeGraph,
    /// Source-index coverage; None when the graph came from the store.
    pub status: Option<SourceIndexStatus>,
    /// Whether the graph was loaded from the durable store.
    pub loaded_from_store: bool,
    /// Total source bytes observed in the inventory.
    pub raw_bytes: usize,
    /// Successfully parsed files.
    pub parsed_files: u64,
    /// Files without a matching provider.
    pub unsupported_files: u64,
    /// Files parsed with recovery.
    pub recovered_files: u64,
    /// Files that failed to load or parse.
    pub failed_files: u64,
    /// Declaration kind/type facts keyed by graph node id.
    pub symbol_types: BTreeMap<String, String>,
    /// Fingerprint of the inventory this graph was built or validated against.
    ///
    /// A later call compares the workspace's current fingerprint with this one
    /// and keeps the graph when they match, so a second tool call costs a walk
    /// instead of a store load.
    pub manifest_digest: String,
    /// Per-file manifest this graph was built or loaded with, when one was
    /// available.
    ///
    /// A patch diffs a fresh walk against it to name the files that moved, so a
    /// graph kept warm in memory can be patched without the store generation
    /// that produced it.
    pub file_manifest: Option<String>,
    /// Files an incremental pass replaced; None for a full build or a reuse.
    pub patched_files: Option<usize>,
}

impl WorkspaceGraph {
    /// One word for where this graph came from.
    #[must_use]
    pub fn origin(&self) -> &'static str {
        if self.loaded_from_store {
            "store"
        } else if self.patched_files.is_some() {
            "patch"
        } else {
            "index"
        }
    }
}

/// Read host context from initialize params.
///
/// The canonical location is
/// `params._meta.codel = { "workspaceId": "...", "root": "..." }`.
/// Top-level `workspaceId`/`root` are accepted for local tests and simple
/// clients, but BSH must use the meta object.
pub fn parse_host_context(params: &Value) -> Result<Option<HostContext>, String> {
    let container = params
        .get("_meta")
        .and_then(|meta| meta.get("codel"))
        .unwrap_or(params);
    let Some(id_value) = container
        .get("workspaceId")
        .or_else(|| container.get("workspace_id"))
    else {
        return Ok(None);
    };
    let id_text = id_value
        .as_str()
        .ok_or_else(|| "host context workspaceId must be a string".to_owned())?;
    let workspace_id = id_text
        .parse()
        .map_err(|_| format!("host context workspaceId is not a UUID: {id_text}"))?;
    let root = container
        .get("root")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    let store_root = container
        .get("storeRoot")
        .or_else(|| container.get("store_root"))
        .and_then(Value::as_str)
        .map(PathBuf::from);
    Ok(Some(HostContext {
        workspace_id,
        root,
        store_root,
    }))
}

/// Read a standalone host context from environment variables.
///
/// Initialize metadata overrides this. Used by both stdio and HTTP launchers.
#[must_use]
pub fn host_from_env() -> Option<HostContext> {
    let workspace_id = std::env::var("CODEL_WORKSPACE_ID").ok()?;
    let workspace_id = workspace_id.parse().ok()?;
    Some(HostContext {
        workspace_id,
        root: std::env::var_os("CODEL_ROOT").map(PathBuf::from),
        store_root: std::env::var_os("CODEL_STORE_ROOT").map(PathBuf::from),
    })
}

/// Build the index and candidate graph for one root.
pub fn load_workspace(
    host: &HostContext,
    root: &Path,
    scip_index: Option<&Path>,
) -> Result<WorkspaceGraph, String> {
    load_workspace_with_limits(host, root, scip_index, ScanLimits::default())
}

/// Fingerprint a workspace without parsing it or touching the store.
///
/// One walk and one pass over the entries the walk already stat'ed, so a
/// caller can decide whether the graph it holds is still current for a reading
/// cost of a walk instead of a store load.
///
/// # Errors
///
/// Returns the reason the root could not be opened or walked.
pub fn manifest_digest(host: &HostContext, root: &Path) -> Result<String, String> {
    let descriptor = WorkspaceDescriptor::new(host.workspace_id, root)
        .map_err(|error| format!("workspace root rejected: {error}"))?;
    let filesystem = WorkspaceFs::open(&descriptor)
        .map_err(|error| format!("workspace open failed: {error}"))?;
    let budget = ScanBudget::new(ScanLimits::default());
    let phase = Phase::start("manifest-scan");
    let scan = scan_workspace(&filesystem, &budget);
    drop(phase);
    Ok(metadata_manifest_digest(&scan))
}

/// Build the index for one root under explicit scan limits.
///
/// One load is one walk: the manifest digest, the store lookup and the index
/// pass all read the same inventory, so the tree is enumerated once and the
/// scan budget of the walk is the budget of the pass that reads the files it
/// accepted. Splitting them into a manifest scan and an index scan spent the
/// entry, file and time limits twice on the same files and doubled the walk.
fn load_workspace_with_limits(
    host: &HostContext,
    root: &Path,
    scip_index: Option<&Path>,
    limits: ScanLimits,
) -> Result<WorkspaceGraph, String> {
    let descriptor = WorkspaceDescriptor::new(host.workspace_id, root)
        .map_err(|error| format!("workspace root rejected: {error}"))?;
    let filesystem = WorkspaceFs::open(&descriptor)
        .map_err(|error| format!("workspace open failed: {error}"))?;
    let scip_digest = scip_index.map(scip_digest).transpose()?.unwrap_or_default();

    let budget = ScanBudget::new(limits);
    let phase = Phase::start("manifest-scan");
    let scan = scan_workspace(&filesystem, &budget);
    drop(phase);
    let phase = Phase::start("manifest-digest");
    let digest = metadata_manifest_digest(&scan);
    drop(phase);
    // An empty manifest is the digest of a walk that accepted no file at all,
    // so it says nothing about the sources; matching it against the store would
    // pin a workspace to a generation built the same way.
    let manifest_covers_files = scan
        .entries
        .iter()
        .any(|entry| entry.kind == codel::WorkspaceEntryKind::File);
    if std::env::var_os("CODEL_TIMING").is_some() {
        let files = scan
            .entries
            .iter()
            .filter(|entry| entry.kind == codel::WorkspaceEntryKind::File)
            .count();
        eprintln!("codel-timing: load-digest {} files {files}", &digest[..16]);
    }

    if let Some(store_root) = &host.store_root {
        if !manifest_covers_files {
            eprintln!("codel-mcp: the workspace manifest saw no files; re-indexing");
        } else {
            let phase = Phase::start("store-load");
            let loaded = GraphStore::new(store_root, host.workspace_id).load_with_metadata();
            drop(phase);
            let loaded = match loaded {
                Ok(loaded) => loaded,
                Err(error) => {
                    eprintln!("codel-mcp: graph store load failed: {error}");
                    None
                }
            };
            if let Some((graph, stored_digest, metadata)) = loaded {
                let scip_matches =
                    metadata.get("scip_digest").map(String::as_str) == Some(scip_digest.as_str());
                if stored_digest == digest && scip_matches {
                    let symbol_types = metadata
                        .get("symbol_types")
                        .and_then(|value| serde_json::from_str(value).ok())
                        .unwrap_or_default();
                    return Ok(WorkspaceGraph {
                        descriptor,
                        graph,
                        status: None,
                        loaded_from_store: true,
                        raw_bytes: inventory_bytes(&scan),
                        parsed_files: 0,
                        unsupported_files: 0,
                        recovered_files: 0,
                        failed_files: 0,
                        symbol_types,
                        manifest_digest: digest,
                        file_manifest: metadata.get(codel::FILE_MANIFEST_KEY).cloned(),
                        patched_files: None,
                    });
                }
                if scip_matches {
                    // The stored generation is stale by a few files: patch
                    // those instead of re-parsing the whole workspace.
                    match patch_stored_generation(PatchRequest {
                        host,
                        root,
                        store_root: Some(store_root),
                        filesystem: &filesystem,
                        budget: &budget,
                        scan: &scan,
                        digest: &digest,
                        scip_digest: &scip_digest,
                        base: graph.to_snapshot(),
                        previous: metadata
                            .get(codel::FILE_MANIFEST_KEY)
                            .and_then(|text| FileManifest::from_metadata(text)),
                        symbol_types: metadata
                            .get("symbol_types")
                            .and_then(|text| serde_json::from_str(text).ok())
                            .unwrap_or_default(),
                    }) {
                        Ok(Some(patched)) => {
                            return Ok(WorkspaceGraph {
                                descriptor,
                                graph: patched.graph,
                                status: Some(patched.status),
                                loaded_from_store: false,
                                raw_bytes: inventory_bytes(&scan),
                                parsed_files: patched.parsed_files,
                                unsupported_files: patched.unsupported_files,
                                recovered_files: patched.recovered_files,
                                failed_files: patched.failed_files,
                                symbol_types: patched.symbol_types,
                                manifest_digest: digest,
                                file_manifest: patched.file_manifest,
                                patched_files: Some(patched.patched_files),
                            });
                        }
                        Ok(None) => {
                            eprintln!("codel-mcp: graph store is stale; re-indexing");
                        }
                        Err(error) => {
                            eprintln!("codel-mcp: graph patch failed; re-indexing: {error}");
                        }
                    }
                } else {
                    eprintln!("codel-mcp: the SCIP index moved; re-indexing");
                }
            }
        }
    }
    let providers = providers();
    // The walk above is this load's walk: the pass reads the files it accepted
    // instead of enumerating the tree a second time under a second budget.
    let phase = Phase::start("parse");
    let report = codel::index_workspace_scanned(&filesystem, &budget, &scan, &providers);
    drop(phase);
    let phase = Phase::start("candidates");
    let candidates = build_symbol_candidates(host.workspace_id, &report);
    drop(phase);
    let candidates = candidates.map_err(|error| format!("symbol candidates failed: {error}"))?;
    let relations = relation_facts(&report);
    let inventory = file_inventory(&report.scan);
    let (imports, mut symbol_edges) = resolve_edges(&report, &candidates, &inventory);
    let scip_index = scip_index.map(Path::to_path_buf).or_else(|| {
        let marker = root.join(".codel/scip-index");
        let stored = std::fs::read_to_string(marker).ok()?;
        let stored = PathBuf::from(stored.trim());
        Some(if stored.is_absolute() {
            stored
        } else {
            root.join(stored)
        })
    });
    if let Some(index) = scip_index
        && let Ok(references) = codel::load_scip_index(&index, root)
    {
        symbol_edges.extend(codel::scip_symbol_edges(&references, &candidates));
    }
    let phase = Phase::start("symbol-types");
    let symbol_types = symbol_types_for(&report, &candidates);
    drop(phase);
    let phase = Phase::start("graph-build");
    let graph = CodeGraph::build_with_symbols(&candidates, &relations, &imports, &symbol_edges);
    drop(phase);
    let graph = graph.map_err(|error| format!("candidate graph failed: {error}"))?;
    let stats = codel::file_statistics(&report, &candidates);
    // The per-file manifest is what lets a later load - or a graph kept warm in
    // memory - name the files that moved instead of re-parsing the workspace to
    // find out.
    let file_manifest = match codel::manifest_for_pass(&report.scan, &stats, None).to_metadata() {
        Ok(text) => Some(text),
        Err(error) => {
            eprintln!("codel-mcp: file manifest skipped: {error}");
            None
        }
    };
    if let Some(store_root) = &host.store_root {
        // A walk that accepted no file at all is a truncated or empty walk, not
        // a workspace whose sources are gone: publishing it would replace a
        // good generation with an empty one under the same store id.
        if !manifest_covers_files {
            eprintln!("codel-mcp: the index pass saw no files; keeping the stored generation");
        }
        if std::env::var_os("CODEL_TIMING").is_some() {
            let files = scan
                .entries
                .iter()
                .filter(|entry| entry.kind == codel::WorkspaceEntryKind::File)
                .count();
            eprintln!("codel-timing: save-digest {} files {files}", &digest[..16]);
        }
        let mut metadata = BTreeMap::new();
        metadata.insert("scip_digest".to_owned(), scip_digest);
        if let Ok(types) = serde_json::to_string(&symbol_types) {
            metadata.insert("symbol_types".to_owned(), types);
        }
        // The per-file manifest is what lets a later load name the files that
        // moved instead of re-parsing the workspace to find out.
        if let Some(text) = &file_manifest {
            metadata.insert(codel::FILE_MANIFEST_KEY.to_owned(), text.clone());
        }
        let phase = Phase::start("store-save");
        let saved = if manifest_covers_files {
            GraphStore::new(store_root, host.workspace_id)
                .save_with_digest_and_metadata(&graph, &digest, &metadata)
        } else {
            Ok(())
        };
        drop(phase);
        if let Err(error) = saved {
            eprintln!("codel-mcp: graph store save failed: {error}");
        }
    }
    Ok(WorkspaceGraph {
        descriptor,
        graph,
        status: Some(report.status),
        loaded_from_store: false,
        raw_bytes: inventory_bytes(&scan),
        parsed_files: report.parsed_files,
        unsupported_files: report.unsupported_files,
        recovered_files: report.recovered_files,
        failed_files: report.failed_files,
        symbol_types,
        manifest_digest: digest,
        file_manifest,
        patched_files: None,
    })
}

/// The language providers one index pass parses with.
///
/// Shared by the full build and the patch, so an incremental pass sees exactly
/// the languages a full one does.
fn providers() -> Vec<&'static dyn LanguageProvider> {
    static RUST: RustProvider = RustProvider;
    static TYPESCRIPT: TypeScriptProvider = TypeScriptProvider;
    static PYTHON: PythonProvider = PythonProvider;
    let mut providers: Vec<&'static dyn LanguageProvider> = vec![&RUST, &TYPESCRIPT, &PYTHON];
    for provider in &GrammarProvider::ALL {
        providers.push(provider);
    }
    providers
}

/// Relationship facts of the files one pass parsed.
fn relation_facts(report: &SourceIndexReport) -> Vec<(PathBuf, RelationFact)> {
    let mut relations = Vec::new();
    for file in &report.files {
        if let Some(parse) = &file.parse {
            for relation in &parse.relations {
                relations.push((file.path.clone(), relation.clone()));
            }
        }
    }
    relations
}

/// Every file one walk accepted, by path.
///
/// A pass resolves an import against this inventory rather than against the
/// files it parsed, so a patched file can still import a file the patch left
/// alone.
fn file_inventory(scan: &codel::WorkspaceScanReport) -> BTreeSet<PathBuf> {
    scan.entries
        .iter()
        .filter(|entry| entry.kind == WorkspaceEntryKind::File)
        .map(|entry| entry.relative_path.clone())
        .collect()
}

/// Imports and scoped symbol edges the resolvers derive for one pass.
fn resolve_edges(
    report: &SourceIndexReport,
    candidates: &SymbolCandidateReport,
    inventory: &BTreeSet<PathBuf>,
) -> (Vec<ImportEdge>, Vec<ScopedSymbolEdge>) {
    let java = JavaResolver;
    let javascript = JavaScriptResolver;
    let includes = CIncludeResolver;
    let go = GoResolver;
    let csharp = CSharpResolver;
    let ruby = RubyResolver;
    let php = PhpResolver;
    let kotlin = KotlinResolver;
    let scala = ScalaResolver;
    let phase = Phase::start("import-resolvers");
    let mut imports = Vec::new();
    imports.extend(java.resolve(&report.files, inventory));
    imports.extend(javascript.resolve(&report.files, inventory));
    imports.extend(includes.resolve(&report.files, inventory));
    imports.extend(go.resolve(&report.files, inventory));
    imports.extend(csharp.resolve(&report.files, inventory));
    imports.extend(ruby.resolve(&report.files, inventory));
    imports.extend(php.resolve(&report.files, inventory));
    imports.extend(kotlin.resolve(&report.files, inventory));
    imports.extend(scala.resolve(&report.files, inventory));
    drop(phase);
    let java_symbols = JavaSymbolResolver;
    let javascript_symbols = JavaScriptSymbolResolver;
    let kotlin_symbols = KotlinSymbolResolver;
    let scala_symbols = ScalaSymbolResolver;
    let php_symbols = PhpSymbolResolver;
    let go_symbols = GoSymbolResolver;
    let csharp_symbols = CSharpSymbolResolver;
    let ruby_symbols = RubySymbolResolver;
    let c_symbols = CIncludeSymbolResolver;
    let cpp_symbols = CppSymbolResolver;
    let java_receivers = JavaReceiverResolver;
    let typescript_receivers = TypeScriptReceiverResolver;
    let csharp_receivers = CSharpReceiverResolver;
    let kotlin_receivers = KotlinReceiverResolver;
    let scala_receivers = ScalaReceiverResolver;
    let go_receivers = GoReceiverResolver;
    let phase = Phase::start("symbol-resolvers");
    let mut symbol_edges = Vec::new();
    symbol_edges.extend(timed_resolve("java", || {
        java_symbols.resolve(&report.files, candidates, &imports)
    }));
    symbol_edges.extend(timed_resolve("javascript", || {
        javascript_symbols.resolve(&report.files, candidates, &imports)
    }));
    symbol_edges.extend(timed_resolve("kotlin", || {
        kotlin_symbols.resolve(&report.files, candidates, &imports)
    }));
    symbol_edges.extend(timed_resolve("scala", || {
        scala_symbols.resolve(&report.files, candidates, &imports)
    }));
    symbol_edges.extend(timed_resolve("php", || {
        php_symbols.resolve(&report.files, candidates, &imports)
    }));
    symbol_edges.extend(timed_resolve("go", || {
        go_symbols.resolve(&report.files, candidates, &imports)
    }));
    symbol_edges.extend(timed_resolve("csharp", || {
        csharp_symbols.resolve(&report.files, candidates, &imports)
    }));
    symbol_edges.extend(timed_resolve("ruby", || {
        ruby_symbols.resolve(&report.files, candidates, &imports)
    }));
    symbol_edges.extend(timed_resolve("c", || {
        c_symbols.resolve(&report.files, candidates, &imports)
    }));
    symbol_edges.extend(timed_resolve("cpp", || {
        cpp_symbols.resolve(&report.files, candidates, &imports)
    }));
    symbol_edges.extend(timed_resolve("java-receiver", || {
        java_receivers.resolve(&report.files, candidates, &imports)
    }));
    symbol_edges.extend(timed_resolve("typescript-receiver", || {
        typescript_receivers.resolve(&report.files, candidates, &imports)
    }));
    symbol_edges.extend(timed_resolve("csharp-receiver", || {
        csharp_receivers.resolve(&report.files, candidates, &imports)
    }));
    symbol_edges.extend(timed_resolve("kotlin-receiver", || {
        kotlin_receivers.resolve(&report.files, candidates, &imports)
    }));
    symbol_edges.extend(timed_resolve("scala-receiver", || {
        scala_receivers.resolve(&report.files, candidates, &imports)
    }));
    symbol_edges.extend(timed_resolve("go-receiver", || {
        go_receivers.resolve(&report.files, candidates, &imports)
    }));
    drop(phase);
    (imports, symbol_edges)
}

/// One resolver's scoped edges, with its cost printed when it is worth knowing.
///
/// The sixteen resolvers share one phase, and a pass that patches a single file
/// still spends most of that phase inside a few of them: naming which ones is
/// the difference between guessing and knowing.
fn timed_resolve(name: &str, run: impl FnOnce() -> Vec<ScopedSymbolEdge>) -> Vec<ScopedSymbolEdge> {
    let started = std::time::Instant::now();
    let edges = run();
    let elapsed = started.elapsed().as_millis();
    if elapsed >= 20 && std::env::var_os("CODEL_TIMING").is_some() {
        eprintln!("codel-timing: resolver {name} {elapsed} ms");
    }
    edges
}

/// Declaration kind/type facts of the files one pass parsed, keyed by node id.
fn symbol_types_for(
    report: &SourceIndexReport,
    candidates: &SymbolCandidateReport,
) -> BTreeMap<String, String> {
    let mut symbol_types = BTreeMap::new();
    // One fact binds to a declaration in its own file, so the catalog is
    // grouped by path once. Scanning the whole catalog per fact made this pass
    // quadratic in the workspace's declaration count.
    let mut declarations_by_path: BTreeMap<&Path, Vec<&codel::SymbolRecord>> = BTreeMap::new();
    for symbol in &candidates.symbols {
        declarations_by_path
            .entry(symbol.id.path.as_path())
            .or_default()
            .push(symbol);
    }
    for file in &report.files {
        let Some(parse) = &file.parse else {
            continue;
        };
        let in_file = declarations_by_path.get(file.path.as_path());
        for fact in &parse.facts {
            if !matches!(
                fact.kind,
                SyntaxFactKind::Variable | SyntaxFactKind::Field | SyntaxFactKind::MethodSignature
            ) {
                continue;
            }
            let (Some(name), Some(ty)) = (fact.name.as_deref(), fact.scope_path.first()) else {
                continue;
            };
            let Some(symbol) = in_file
                .into_iter()
                .flatten()
                .filter(|symbol| {
                    symbol.id.start_byte <= fact.range.start_byte
                        && fact.range.end_byte <= symbol.id.end_byte
                        && symbol.name == name
                })
                .min_by_key(|symbol| symbol.id.end_byte.saturating_sub(symbol.id.start_byte))
            else {
                continue;
            };
            symbol_types.insert(NodeId::symbol(&symbol.id).as_str().to_owned(), ty.clone());
        }
    }
    symbol_types
}

/// What one incremental pass produced.
struct PatchedGraph {
    graph: CodeGraph,
    status: SourceIndexStatus,
    symbol_types: BTreeMap<String, String>,
    file_manifest: Option<String>,
    patched_files: usize,
    parsed_files: u64,
    unsupported_files: u64,
    recovered_files: u64,
    failed_files: u64,
}

/// Everything one patch needs.
///
/// The workspace it patches, the walk that named the files that moved, and the
/// generation the patch replaces - either the stored one, or the one a caller
/// keeps warm in memory.
struct PatchRequest<'a> {
    host: &'a HostContext,
    root: &'a Path,
    /// Where to publish the patched generation; None for a read path that must
    /// not write.
    store_root: Option<&'a Path>,
    filesystem: &'a WorkspaceFs,
    scan: &'a codel::WorkspaceScanReport,
    digest: &'a str,
    scip_digest: &'a str,
    base: codel::graph::GraphSnapshot,
    /// The per-file manifest the base generation was built against.
    previous: Option<FileManifest>,
    symbol_types: BTreeMap<String, String>,
    /// The budget the walk that named the moved files ran under.
    ///
    /// The subset parse reads files that walk already accepted, so it spends
    /// the walk's byte allowance instead of opening a second budget of its own.
    budget: &'a ScanBudget,
}

/// Patch a stored generation with the files that moved since it was saved.
fn patch_stored_generation(request: PatchRequest<'_>) -> Result<Option<PatchedGraph>, String> {
    patch_generation(request)
}

/// Patch a graph held in memory with the files that moved since it was built.
///
/// A reader that keeps a workspace's graph warm - the tool call and the MCP
/// server both do - used to have no use for it after an edit: the store was
/// stale, so the load re-parsed the workspace, or loaded the whole stored
/// generation to patch a few files and wrote the result back. Patching the
/// graph in hand answers with one walk, the parse of the files that moved and a
/// merge, and leaves the durable store to the next full build.
///
/// Returns `Ok(None)` when the tree did not move, when the graph carries no file
/// manifest, when a SCIP index contributes edges this pass cannot regenerate,
/// or when the change covers too much of the workspace to pay for a merge; the
/// caller then takes the ordinary load.
///
/// # Errors
///
/// Returns the reason the walk, the parse or the merge could not run.
pub fn patch_workspace(
    host: &HostContext,
    root: &Path,
    previous: &WorkspaceGraph,
) -> Result<Option<WorkspaceGraph>, String> {
    let descriptor = WorkspaceDescriptor::new(host.workspace_id, root)
        .map_err(|error| format!("workspace root rejected: {error}"))?;
    let filesystem = WorkspaceFs::open(&descriptor)
        .map_err(|error| format!("workspace open failed: {error}"))?;
    let budget = ScanBudget::new(ScanLimits::default());
    let phase = Phase::start("manifest-scan");
    let scan = scan_workspace(&filesystem, &budget);
    drop(phase);
    let phase = Phase::start("manifest-digest");
    let digest = metadata_manifest_digest(&scan);
    drop(phase);
    if digest == previous.manifest_digest {
        return Ok(None);
    }
    let patched = patch_generation(PatchRequest {
        host,
        root,
        store_root: None,
        filesystem: &filesystem,
        scan: &scan,
        digest: &digest,
        scip_digest: "",
        base: previous.graph.to_snapshot(),
        previous: previous
            .file_manifest
            .as_deref()
            .and_then(FileManifest::from_metadata),
        symbol_types: previous.symbol_types.clone(),
        budget: &budget,
    })?;
    let Some(patched) = patched else {
        return Ok(None);
    };
    Ok(Some(WorkspaceGraph {
        descriptor,
        graph: patched.graph,
        status: Some(patched.status),
        loaded_from_store: false,
        raw_bytes: inventory_bytes(&scan),
        parsed_files: patched.parsed_files,
        unsupported_files: patched.unsupported_files,
        recovered_files: patched.recovered_files,
        failed_files: patched.failed_files,
        symbol_types: patched.symbol_types,
        manifest_digest: digest,
        file_manifest: patched.file_manifest,
        patched_files: Some(patched.patched_files),
    }))
}

/// Parse the files that moved and merge them into the base generation.
///
/// The walk already named the files whose size or modification time changed, so
/// only those are parsed: the base generation keeps every other file's nodes
/// and edges, and `codel::merge_snapshot` re-points the unchanged edges that
/// pointed into a changed file.
///
/// Returns `Ok(None)` when the patch cannot be trusted - the base carries no
/// readable per-file manifest, the change covers too much of the workspace to
/// pay for a merge, or a SCIP index contributes edges this pass cannot
/// regenerate - so the caller runs the full build instead.
fn patch_generation(request: PatchRequest<'_>) -> Result<Option<PatchedGraph>, String> {
    let PatchRequest {
        host,
        root,
        store_root,
        filesystem,
        scan,
        digest,
        scip_digest,
        base,
        previous,
        mut symbol_types,
        budget,
    } = request;
    if !scip_digest.is_empty() || root.join(".codel/scip-index").exists() {
        return Ok(None);
    }
    let Some(previous) = previous else {
        return Ok(None);
    };
    let current = codel::scan_fingerprints(scan);
    let delta = codel::compute_delta(&previous, &current);
    if !codel::is_incremental_candidate(&delta, current.len()) {
        return Ok(None);
    }
    let affected = delta.affected();
    if std::env::var_os("CODEL_TIMING").is_some() {
        eprintln!(
            "codel-timing: patch {} files ({} added, {} changed, {} deleted)",
            affected.len(),
            delta.added.len(),
            delta.changed.len(),
            delta.deleted.len()
        );
    }
    let phase = Phase::start("patch-parse");
    let providers = providers();
    // The subset parse reads the files the walk already named, so it reads
    // them from that walk's inventory under that walk's budget.
    let report =
        codel::index_workspace_scanned_subset(filesystem, budget, scan, &providers, &affected);
    drop(phase);
    let phase = Phase::start("patch-resolve");
    let candidates = build_symbol_candidates(host.workspace_id, &report)
        .map_err(|error| format!("symbol candidates failed: {error}"))?;
    // A subset build resolves names against the workspace, not against the
    // files it parsed, so the catalog is completed from the generation it
    // patches.
    let extra = codel::catalog_from_snapshot(&base, host.workspace_id, &affected);
    let candidates = codel::extend_catalog(&candidates, extra);
    let relations = relation_facts(&report);
    let inventory = file_inventory(&report.scan);
    let (imports, symbol_edges) = resolve_edges(&report, &candidates, &inventory);
    let fresh = CodeGraph::build_with_symbols(&candidates, &relations, &imports, &symbol_edges)
        .map_err(|error| format!("candidate graph failed: {error}"))?
        .to_snapshot();
    drop(phase);
    let stats = codel::file_statistics(&report, &candidates);
    let carried = codel::carried_coverage(base.coverage, &previous, &stats, &affected);
    let phase = Phase::start("patch-merge");
    let (merged, merge_stats) = codel::merge_snapshot(&base, &fresh, &affected, carried)
        .map_err(|error| format!("graph patch failed: {error}"))?;
    // The type facts of a changed file are re-derived; every file the patch
    // left alone keeps the facts the base generation recorded.
    for node in &base.nodes {
        if affected.contains(&node.path) {
            symbol_types.remove(node.id.as_str());
        }
    }
    let graph = CodeGraph::from_snapshot(merged)
        .map_err(|error| format!("patched graph rejected: {error}"))?;
    drop(phase);
    if std::env::var_os("CODEL_TIMING").is_some() {
        eprintln!(
            "codel-timing: patch kept {} fresh {} repaired {} dropped {} edges",
            merge_stats.kept_edges,
            merge_stats.fresh_edges,
            merge_stats.repaired_edges,
            merge_stats.dropped_edges
        );
    }
    let phase = Phase::start("patch-types");
    symbol_types.extend(symbol_types_for(&report, &candidates));
    drop(phase);
    let manifest = codel::manifest_for_pass(&report.scan, &stats, Some(&previous));
    let file_manifest = match manifest.to_metadata() {
        Ok(text) => Some(text),
        Err(error) => {
            eprintln!("codel-mcp: file manifest skipped: {error}");
            None
        }
    };
    // Publishing is the expensive half of a patch, and a read that only needs
    // an answer leaves the store to the next build.
    if let Some(store_root) = store_root {
        let mut saved = BTreeMap::new();
        saved.insert("scip_digest".to_owned(), scip_digest.to_owned());
        if let Some(text) = &file_manifest {
            saved.insert(codel::FILE_MANIFEST_KEY.to_owned(), text.clone());
        }
        if let Ok(types) = serde_json::to_string(&symbol_types) {
            saved.insert("symbol_types".to_owned(), types);
        }
        let phase = Phase::start("patch-save");
        // Every document behind a file the patch did not touch is byte-identical
        // to the one the shard already holds, so the save carries those
        // fingerprints forward instead of encoding a few hundred thousand
        // untouched documents.
        let unchanged: BTreeSet<PathBuf> = previous
            .files
            .keys()
            .map(PathBuf::from)
            .filter(|path| !affected.contains(path))
            .collect();
        let outcome = GraphStore::new(store_root, host.workspace_id)
            .save_incremental(&graph, digest, &saved, &unchanged);
        drop(phase);
        if let Err(error) = outcome {
            eprintln!("codel-mcp: graph store save failed: {error}");
        }
    }
    Ok(Some(PatchedGraph {
        graph,
        status: report.status,
        symbol_types,
        file_manifest,
        patched_files: affected.len(),
        parsed_files: report.parsed_files,
        unsupported_files: report.unsupported_files,
        recovered_files: report.recovered_files,
        failed_files: report.failed_files,
    }))
}

/// Build the workspace graph from source, ignoring what the store already holds.
///
/// [`load_workspace`] reuses the durable graph while the content manifest still
/// matches; a reader who asks for an index wants a real parse, so this drops the
/// stored generations first and then takes the ordinary path - the same scan,
/// parse and save the first build of a workspace runs.
///
/// # Errors
///
/// Returns the reason the stored generation could not be dropped, or whatever
/// [`load_workspace`] reports.
pub fn rebuild_workspace(host: &HostContext, root: &Path) -> Result<WorkspaceGraph, String> {
    if let Some(store_root) = &host.store_root {
        GraphStore::new(store_root, host.workspace_id)
            .remove()
            .map_err(|error| format!("stored graph could not be dropped: {error}"))?;
    }
    load_workspace(host, root, None)
}

fn scip_digest(path: &Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    if path.is_dir() {
        let mut files = std::fs::read_dir(path)
            .map_err(|error| error.to_string())?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "scip")
            })
            .collect::<Vec<_>>();
        files.sort();
        for file in files {
            hasher.update(file.as_os_str().as_encoded_bytes());
            hasher.update(std::fs::read(&file).map_err(|error| error.to_string())?);
        }
    } else {
        hasher.update(std::fs::read(path).map_err(|error| error.to_string())?);
    }
    Ok(format!("{:?}", hasher.finalize()))
}

fn inventory_bytes(scan: &codel::WorkspaceScanReport) -> usize {
    scan.entries
        .iter()
        .filter(|entry| entry.kind == codel::WorkspaceEntryKind::File)
        .filter_map(|entry| entry.size_bytes)
        .sum::<u64>()
        .min(usize::MAX as u64) as usize
}

/// Extract filesystem roots from a roots/list result.
pub fn roots_from_value(result: &Value) -> Result<Vec<PathBuf>, String> {
    let roots = result
        .get("roots")
        .and_then(Value::as_array)
        .ok_or_else(|| "roots/list result has no roots array".to_owned())?;
    let mut paths = Vec::with_capacity(roots.len());
    for root in roots {
        let uri = root
            .get("uri")
            .and_then(Value::as_str)
            .ok_or_else(|| "roots/list entry has no uri".to_owned())?;
        let path = file_uri_to_path(uri)
            .ok_or_else(|| format!("roots/list uri is not a file URI: {uri}"))?;
        paths.push(path);
    }
    Ok(paths)
}

/// Convert a file:// URI to a local path.
fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let decoded = percent_decode(rest);
    #[cfg(windows)]
    {
        let trimmed = decoded.strip_prefix('/').unwrap_or(&decoded);
        let bytes = trimmed.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return Some(PathBuf::from(trimmed));
        }
    }
    Some(PathBuf::from(decoded))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = decode_hex(bytes[index + 1]);
            let low = decode_hex(bytes[index + 2]);
            if let (Some(high), Some(low)) = (high, low) {
                output.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn decode_hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codel::WorkspaceId;

    /// A scratch checkout holding two Rust sources, plus a store beside them.
    fn scratch() -> (tempfile::TempDir, PathBuf, HostContext) {
        let directory = tempfile::tempdir().expect("a scratch checkout");
        let root = directory.path().to_path_buf();
        std::fs::create_dir_all(root.join("src")).expect("a source folder");
        std::fs::write(root.join("src/a.rs"), "pub fn a() -> u32 { 1 }\n").expect("a source");
        std::fs::write(root.join("src/b.rs"), "pub fn b() -> u32 { 2 }\n").expect("a source");
        let host = HostContext {
            workspace_id: WorkspaceId::new(),
            root: Some(root.clone()),
            store_root: Some(root.join(".codel/store")),
        };
        (directory, root, host)
    }

    #[test]
    fn one_walk_feeds_both_the_manifest_and_the_index_pass() {
        let (_directory, root, host) = scratch();
        // One budget serves the whole load: the walk spends the entry and file
        // allowance, and the pass reads the files that walk accepted under the
        // same budget. A pass that re-checked the spent allowance would index an
        // empty workspace here.
        let limits = ScanLimits {
            max_files: 1,
            ..ScanLimits::default()
        };
        let graph = load_workspace_with_limits(&host, &root, None, limits).expect("the build");
        assert_eq!(
            graph.parsed_files, 1,
            "the index pass read the one file the walk accepted"
        );
        assert!(
            graph.graph.nodes().count() > 0,
            "the graph holds the symbol"
        );
    }

    #[test]
    fn a_matching_manifest_reuses_the_stored_generation() {
        let (_directory, root, host) = scratch();
        let first = load_workspace(&host, &root, None).expect("the first build");
        assert!(!first.loaded_from_store, "the first build parses");
        assert_eq!(first.parsed_files, 2, "both sources are parsed");
        let nodes = first.graph.nodes().count();
        drop(first);
        let second = load_workspace(&host, &root, None).expect("the second load");
        assert!(second.loaded_from_store, "the stored generation is reused");
        assert_eq!(second.graph.nodes().count(), nodes);
    }

    #[test]
    fn a_stale_generation_is_patched_with_the_files_that_moved() {
        let (_directory, root, host) = scratch();
        for index in 0..6 {
            std::fs::write(
                root.join(format!("src/m{index}.rs")),
                format!("pub fn m{index}() -> u32 {{ {index} }}\n"),
            )
            .expect("a source");
        }
        let first = load_workspace(&host, &root, None).expect("the first build");
        assert_eq!(first.parsed_files, 8, "the first build parses every source");
        assert_eq!(first.patched_files, None, "the first build is not a patch");
        let nodes = first.graph.nodes().count();
        drop(first);

        // One edit in a workspace of eight files is what a patch is for: the
        // walk names the file and the other seven keep their stored region.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(
            root.join("src/m3.rs"),
            "pub fn m3() -> u32 { 99 }\npub fn added() -> u32 { 5 }\n",
        )
        .expect("the edit");
        let patched = load_workspace(&host, &root, None).expect("the patch");
        assert_eq!(patched.patched_files, Some(1), "one file moved");
        assert_eq!(patched.parsed_files, 1, "only the moved file is parsed");
        assert!(
            !patched.loaded_from_store,
            "a patch is a build, not a reuse"
        );
        assert!(
            patched.graph.nodes().count() > nodes,
            "the declaration the edit added is in the graph"
        );
        assert!(
            patched
                .graph
                .nodes()
                .any(|node| node.name == "added" && node.path == Path::new("src/m3.rs")),
            "the new declaration belongs to the edited file"
        );

        // The patch is published, so the next load reuses it instead of
        // patching the same file again.
        drop(patched);
        let reused = load_workspace(&host, &root, None).expect("the reload");
        assert!(reused.loaded_from_store, "the patched generation is stored");
        assert_eq!(
            reused.graph.nodes().count(),
            nodes + 1,
            "the edited file contributes one more declaration"
        );
    }

    #[test]
    fn a_graph_held_in_memory_is_patched_without_a_store() {
        let directory = tempfile::tempdir().expect("a scratch checkout");
        let root = directory.path().to_path_buf();
        std::fs::create_dir_all(root.join("src")).expect("a source folder");
        for index in 0..6 {
            std::fs::write(
                root.join(format!("src/m{index}.rs")),
                format!("pub fn m{index}() -> u32 {{ {index} }}\n"),
            )
            .expect("a source");
        }
        // A reader that keeps its graph warm has no store beside it: the patch
        // has to answer from the graph in hand.
        let host = HostContext {
            workspace_id: WorkspaceId::new(),
            root: Some(root.clone()),
            store_root: None,
        };
        let first = load_workspace(&host, &root, None).expect("the first build");
        assert!(
            first.file_manifest.is_some(),
            "the build records its manifest"
        );
        let nodes = first.graph.nodes().count();
        assert!(
            patch_workspace(&host, &root, &first)
                .expect("the check")
                .is_none(),
            "a tree that did not move is not patched"
        );

        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(
            root.join("src/m2.rs"),
            "pub fn m2() -> u32 { 99 }\npub fn added() -> u32 { 7 }\n",
        )
        .expect("the edit");
        let patched = patch_workspace(&host, &root, &first)
            .expect("the patch")
            .expect("one file moved, so the graph is patched");
        assert_eq!(patched.patched_files, Some(1), "one file moved");
        assert_eq!(patched.parsed_files, 1, "only the moved file is parsed");
        assert!(
            patched.graph.nodes().count() > nodes,
            "the declaration the edit added is in the graph"
        );
        assert!(
            patched
                .graph
                .nodes()
                .any(|node| node.name == "added" && node.path == Path::new("src/m2.rs")),
            "the new declaration belongs to the edited file"
        );
        assert!(
            patched
                .graph
                .nodes()
                .any(|node| node.name == "m5" && node.path == Path::new("src/m5.rs")),
            "a file the patch left alone keeps its declarations"
        );
        assert!(
            !root.join(".codel/store").exists(),
            "a patch of an in-memory graph writes nothing"
        );
    }

    #[test]
    fn a_walk_that_sees_no_file_neither_reuses_nor_replaces_the_store() {
        let (_directory, root, host) = scratch();
        let good = load_workspace(&host, &root, None).expect("the good build");
        let nodes = good.graph.nodes().count();
        drop(good);
        // `max_entries: 1` stops the walk at the root listing, so this build
        // sees no source at all - it must not answer from, or overwrite, the
        // generation the good build published.
        let starved = ScanLimits {
            max_entries: 1,
            ..ScanLimits::default()
        };
        let empty = load_workspace_with_limits(&host, &root, None, starved).expect("the walk");
        assert!(!empty.loaded_from_store, "an empty manifest proves nothing");
        assert_eq!(empty.parsed_files, 0, "the walk reached no source file");
        drop(empty);
        let again = load_workspace(&host, &root, None).expect("the reload");
        assert!(again.loaded_from_store, "the good generation survived");
        assert_eq!(again.graph.nodes().count(), nodes);
    }
}
