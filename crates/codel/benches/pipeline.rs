//! Codel index/persistence pipeline benchmark (issue #464).
//!
//! `harness = false` and no benchmark dependency: the crate has no criterion (or
//! rand, or chrono) in its tree, so this binary times the real public API with
//! `std::time::Instant`, builds its own deterministic fixtures on a temp dir,
//! and prints one line per stage:
//!
//! ```text
//! bench <workload> <stage> p50 <ms>
//! ```
//!
//! Every stage is a median over [`MIN_RUNS`] runs after one unmeasured warm-up
//! run, so the file cache is warm and the first run's segment decode does not
//! set the number.
//!
//! Stages, per workload:
//!
//! | stage | what it measures |
//! |-------|------------------|
//! | `cold_index` | walk + read + parse the fixture tree, build symbol candidates, build the graph |
//! | `cold_index_parse` | the walk/read/parse part of `cold_index` |
//! | `cold_index_graph_build` | `build_symbol_candidates` + `CodeGraph::build` |
//! | `load_total` | `GraphStore::load_with_metadata` on a warm store |
//! | `load_open` | `Shard::open` of the graph shard (manifest read) |
//! | `load_decode` | every live document decoded out of its segment |
//! | `load_reconcile` | the live-set merge: newest copy per id across segments |
//! | `load_reconstruct` | `CodeGraph::from_snapshot` over the loaded graph's snapshot |
//! | `load_validate` | the digest check and the rest of the load: `load_total` minus the four measured stages |
//! | `refresh_nochange` | a save that finds nothing changed (every path named unchanged) |
//! | `save_full` | a full save into an emptied store |
//! | `save_incremental` | a save of one changed file with every other path carried |
//! | `save_add_one_file` | a save that adds one file, its symbol and the contains edge |
//! | `save_delete_one_file` | a save that drops one file and every edge that touched it |
//! | `compact` | the shard's merge pass over the segments edits accumulate |
//!
//! The baseline lives at `crates/codel/benches/baseline.json`. With
//! `CODEL_BENCH_WRITE_BASELINE=1` this bench rewrites it; otherwise it compares
//! and marks a stage `regression` when it is more than 25% slower.
//!
//! `CODEL_BENCH_RUNS=<n>` raises the run count (5 is the floor: a p50 over fewer
//! samples is noise).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use codel::graph::GraphSnapshot;
use codel::storage::segment::SegmentId;
use codel::storage::shard::Shard;
use codel::{
    CodeGraph, EdgeKind, EvidenceClass, GraphCoverage, GraphEdge, GraphNode, GraphStore,
    IgnorePolicy, NodeId, NodeKind, ScanBudget, ScanLimits, SourceRange, SymbolId, SymbolKind,
    WorkspaceDescriptor, WorkspaceFs, WorkspaceId, build_symbol_candidates, index_rust_workspace,
};
use serde_json::Value;
use tempfile::tempdir;

/// Runs per stage: `p50` over fewer than five samples is noise.
const MIN_RUNS: usize = 5;

/// A stage this much slower than the baseline is reported as a regression.
///
/// Five samples of the same stage on the same host spread by about ten percent
/// (`refresh_nochange` has been seen at -13% and `save_full` at +9% between two
/// back-to-back runs), so a tighter threshold would mark noise as a change and
/// teach the reader to ignore the marker.
const REGRESSION_THRESHOLD_PCT: f64 = 25.0;

/// Documents one incremental add stores: a file node, a symbol node, one edge.
const ADDED_DOCUMENTS_PER_RUN: usize = 3;

/// Edits made before a compaction fixture is handed to the merge.
///
/// Every edit appends one small segment next to the copy it supersedes, so the
/// shard holds the shape a re-indexed workspace leaves behind: one big
/// generation and a handful of deltas the store's own merges have not folded in
/// yet.
const COMPACTION_APPENDS: usize = 8;

/// One measured shape of the corpus the pipeline runs over.
///
/// File count alone is not a descriptor: two corpora of the same size can differ
/// by an order of magnitude in nodes and edges, which is what a save walks.
struct Workload {
    /// Name printed in every stage line and written into the baseline.
    name: &'static str,
    /// Source files in the tree.
    files: usize,
    /// Declarations per file.
    symbols_per_file: usize,
    /// Import edges per file, into symbols of other files.
    imports_per_file: usize,
    /// Call edges per declaration, onto declarations of other files.
    calls_per_symbol: usize,
}

const WORKLOADS: [Workload; 3] = [
    Workload {
        name: "small",
        files: 500,
        symbols_per_file: 3,
        imports_per_file: 2,
        calls_per_symbol: 0,
    },
    Workload {
        name: "medium",
        files: 5_000,
        symbols_per_file: 3,
        imports_per_file: 2,
        calls_per_symbol: 0,
    },
    // Node- and edge-dense at a smaller file count: four times the declarations
    // per file and call edges on top, so per-file cost and per-node cost are
    // visibly different numbers.
    Workload {
        name: "dense",
        files: 1_000,
        symbols_per_file: 12,
        imports_per_file: 4,
        calls_per_symbol: 2,
    },
];

/// One workload's medians, in print order.
struct WorkloadResult {
    name: &'static str,
    stages: Vec<(&'static str, f64)>,
    counts: Vec<(&'static str, u64)>,
}

fn main() {
    let runs = runs_from_env();
    let write_baseline =
        std::env::var("CODEL_BENCH_WRITE_BASELINE").is_ok_and(|value| value == "1");
    let baseline_path = baseline_path();
    let baseline = if write_baseline {
        None
    } else {
        read_baseline(&baseline_path)
    };

    println!(
        "info host {}/{} runs={runs} mode={}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        if write_baseline { "write" } else { "compare" }
    );
    if !write_baseline {
        match baseline {
            Some(_) => println!("info baseline {} (read)", baseline_path.display()),
            None => println!(
                "info baseline missing at {}; run with CODEL_BENCH_WRITE_BASELINE=1 to create it",
                baseline_path.display()
            ),
        }
    }

    // `CODEL_BENCH_WORKLOAD=small` runs one workload: useful while iterating on
    // a stage, and a filter, not a different measurement.
    let only = std::env::var("CODEL_BENCH_WORKLOAD").ok();
    let selected: Vec<&Workload> = WORKLOADS
        .iter()
        .filter(|workload| only.as_deref().is_none_or(|name| name == workload.name))
        .collect();
    if selected.is_empty() {
        eprintln!("no workload matches CODEL_BENCH_WORKLOAD={only:?}");
        std::process::exit(1);
    }
    let results: Vec<WorkloadResult> = selected
        .into_iter()
        .map(|workload| run_workload(workload, runs))
        .collect();

    let mut compared = 0usize;
    let mut regressions = 0usize;
    for result in &results {
        println!(
            "info {} counts {}",
            result.name,
            counts_line(&result.counts)
        );
        for (stage, p50_ms) in &result.stages {
            match baseline
                .as_ref()
                .and_then(|baseline| baseline_stage(baseline, result.name, stage))
            {
                Some(base) => {
                    let delta = if base > 0.0 {
                        (p50_ms - base) / base * 100.0
                    } else {
                        0.0
                    };
                    let marker = if delta > REGRESSION_THRESHOLD_PCT {
                        regressions += 1;
                        "regression"
                    } else {
                        "ok"
                    };
                    compared += 1;
                    println!(
                        "bench {} {stage} p50 {p50_ms:.3} delta {delta:+.1}% {marker}",
                        result.name
                    );
                }
                None => println!("bench {} {stage} p50 {p50_ms:.3}", result.name),
            }
        }
    }

    if write_baseline {
        let document = baseline_document(&results);
        match serde_json::to_string_pretty(&document)
            .map_err(std::io::Error::other)
            .and_then(|text| fs::write(&baseline_path, format!("{text}\n")))
        {
            Ok(()) => println!("info baseline written {}", baseline_path.display()),
            Err(error) => {
                eprintln!(
                    "baseline write failed for {}: {error}",
                    baseline_path.display()
                );
                std::process::exit(1);
            }
        }
    } else if baseline.is_some() {
        println!(
            "info baseline compared {compared} stages, {regressions} regression(s) over {REGRESSION_THRESHOLD_PCT:.0}%"
        );
    }
}

/// The run count: five by default, and never fewer than five.
fn runs_from_env() -> usize {
    std::env::var("CODEL_BENCH_RUNS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(MIN_RUNS)
        .max(MIN_RUNS)
}

/// The checked-in baseline, next to this source file.
fn baseline_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("benches")
        .join("baseline.json")
}

/// Measure every stage of one workload.
fn run_workload(workload: &Workload, runs: usize) -> WorkloadResult {
    let workspace = WorkspaceId::new();
    let directory = tempdir().expect("bench temp dir");
    let prepared = snapshot_for(workload, workspace);
    let graph = CodeGraph::from_snapshot(prepared.clone()).expect("fixture graph");
    let base_paths: BTreeSet<PathBuf> = prepared
        .nodes
        .iter()
        .map(|node| node.path.clone())
        .collect();
    let node_count = prepared.nodes.len() as u64;
    let edge_count = prepared.edges.len() as u64;
    let nodes_and_edges = (node_count + edge_count) as usize;
    let mut stages: Vec<(&'static str, f64)> = Vec::new();

    // ---- cold index -------------------------------------------------------
    mark("cold_index");
    let sources = tempdir().expect("bench source tree");
    write_source_tree(sources.path(), workload);
    let descriptor =
        WorkspaceDescriptor::new(workspace, sources.path()).expect("workspace descriptor");
    let mut parse_samples: Vec<f64> = Vec::new();
    let mut build_samples: Vec<f64> = Vec::new();
    let mut files_scanned = 0u64;
    let cold = measure(runs, |run| {
        let started = Instant::now();
        let budget = ScanBudget::new(ScanLimits::default());
        let workspace_fs = WorkspaceFs::open(&descriptor).expect("workspace fs");
        let report = index_rust_workspace(&workspace_fs, &budget, &IgnorePolicy::default());
        let parse_ms = millis(started);
        let started = Instant::now();
        let candidates =
            build_symbol_candidates(workspace_fs.workspace_id(), &report).expect("candidates");
        let built = CodeGraph::build(&candidates).expect("graph from candidates");
        let build_ms = millis(started);
        std::hint::black_box(&built);
        if run > 0 {
            parse_samples.push(parse_ms);
            build_samples.push(build_ms);
            files_scanned = report.scan.entries.len() as u64;
        }
        parse_ms + build_ms
    });
    stages.push(("cold_index", p50(cold)));
    stages.push(("cold_index_parse", p50(parse_samples)));
    stages.push(("cold_index_graph_build", p50(build_samples)));

    // ---- full save --------------------------------------------------------
    mark("save_full");
    let full_store = GraphStore::new(directory.path().join("full"), workspace);
    let full = measure(runs, |_run| {
        full_store.remove().expect("clear store");
        let started = Instant::now();
        full_store.save(&graph).expect("full save");
        millis(started)
    });
    stages.push(("save_full", p50(full)));

    // ---- warm load, in its stages ----------------------------------------
    mark("load");
    let load_store = GraphStore::new(directory.path().join("load"), workspace);
    load_store.save(&graph).expect("seed load store");
    let mut open_samples: Vec<f64> = Vec::new();
    let mut decode_samples: Vec<f64> = Vec::new();
    let mut reconcile_samples: Vec<f64> = Vec::new();
    let mut reconstruct_samples: Vec<f64> = Vec::new();
    let mut validate_samples: Vec<f64> = Vec::new();
    let mut documents_read = 0u64;
    let load = measure(runs, |run| {
        let started = Instant::now();
        let loaded = load_store
            .load_with_metadata()
            .expect("load")
            .expect("present");
        let total_ms = millis(started);
        std::hint::black_box(&loaded);

        let started = Instant::now();
        let shard = Shard::open(load_store.shard_dir()).expect("open graph shard");
        let open_ms = millis(started);
        let snapshot = shard.snapshot();

        let started = Instant::now();
        let rows = snapshot.take_all_live().expect("decode live documents");
        let decode_ms = millis(started);

        let started = Instant::now();
        let versions = snapshot.versions();
        let live = snapshot.live_docs();
        let reconcile_ms = millis(started);
        std::hint::black_box((versions.len(), live));

        // The snapshot is the load's own output shape; building it is setup, so
        // only `from_snapshot` is timed.
        let rebuilt = prepared.clone();
        let started = Instant::now();
        let rebuilt = CodeGraph::from_snapshot(rebuilt).expect("reconstruct graph");
        let reconstruct_ms = millis(started);
        std::hint::black_box(&rebuilt);

        // The digest check folds every live id with the fingerprint its
        // document carries. It has no public seam of its own, so the bench
        // repeats the arithmetic over the rows it just decoded - see
        // `document_digest`.
        let started = Instant::now();
        let digest = rows
            .iter()
            .filter_map(|row| {
                row.source
                    .get(STORED_FINGERPRINT_FIELD)
                    .and_then(Value::as_u64)
                    .map(|fingerprint| document_digest(&row.id, fingerprint))
            })
            .fold(0u64, u64::wrapping_add);
        let validate_ms = millis(started);
        std::hint::black_box(digest);

        if run > 0 {
            open_samples.push(open_ms);
            decode_samples.push(decode_ms);
            reconcile_samples.push(reconcile_ms);
            reconstruct_samples.push(reconstruct_ms);
            validate_samples.push(validate_ms);
            documents_read = rows.len() as u64;
        }
        total_ms
    });
    let total_p50 = p50(load);
    let open_p50 = p50(open_samples);
    let decode_p50 = p50(decode_samples);
    let reconcile_p50 = p50(reconcile_samples);
    let reconstruct_p50 = p50(reconstruct_samples);
    // `load_total` is the end-to-end number and is NOT the sum of the stages
    // below: each stage is timed on its own pass over the same generation, and a
    // stage that re-reads the shard pays for that read. The stage numbers say
    // what each part of a load costs; `load_total` says what a load costs.
    let validate_p50 = p50(validate_samples);
    stages.push(("load_total", total_p50));
    stages.push(("load_open", open_p50));
    stages.push(("load_decode", decode_p50));
    stages.push(("load_reconcile", reconcile_p50));
    stages.push(("load_reconstruct", reconstruct_p50));
    stages.push(("load_validate", validate_p50));

    // ---- no-change refresh -----------------------------------------------
    mark("refresh");
    let refresh_store = GraphStore::new(directory.path().join("refresh"), workspace);
    refresh_store.save(&graph).expect("seed refresh store");
    let refresh = measure(runs, |_run| {
        let started = Instant::now();
        refresh_store
            .save_incremental(&graph, "", &BTreeMap::new(), &base_paths)
            .expect("no-change refresh");
        millis(started)
    });
    stages.push(("refresh_nochange", p50(refresh)));

    // ---- one-file add / change / delete ----------------------------------
    mark("change_add_delete");
    // One store per stage: each stage rolls its own graph forward, and a shared
    // store would make every stage's first run rewrite the previous stage's
    // edits as well as its own.
    let change_store = GraphStore::new(directory.path().join("change"), workspace);
    change_store.save(&graph).expect("seed change store");
    let add_store = GraphStore::new(directory.path().join("add"), workspace);
    add_store.save(&graph).expect("seed add store");
    let delete_store = GraphStore::new(directory.path().join("delete"), workspace);
    delete_store.save(&graph).expect("seed delete store");

    // Each run changes a different file, so every run writes exactly one
    // document: the graph is rolled forward instead of rebuilt from the base,
    // which would revert the previous run's edit and write two.
    let mut rolling = prepared.clone();
    let change = measure(runs, |run| {
        let target = file_path(run % workload.files);
        for node in &mut rolling.nodes {
            if node.path == target && matches!(node.kind, NodeKind::Symbol(_)) {
                node.name = format!("changed_{run}");
            }
        }
        let changed = CodeGraph::from_snapshot(rolling.clone()).expect("changed graph");
        let unchanged: BTreeSet<PathBuf> = base_paths
            .iter()
            .filter(|path| path.as_path() != target.as_path())
            .cloned()
            .collect();
        let started = Instant::now();
        change_store
            .save_incremental(&changed, "", &BTreeMap::new(), &unchanged)
            .expect("incremental save");
        millis(started)
    });
    stages.push(("save_incremental", p50(change)));

    let mut rolling_add = prepared.clone();
    let add = measure(runs, |run| {
        let added_path = PathBuf::from(format!("src/added_{run:03}.rs"));
        let file_id = NodeId::file(&added_path);
        let (symbol_id, start_byte, end_byte) = symbol_node(workspace, &added_path, 0);
        rolling_add.nodes.push(GraphNode {
            id: file_id.clone(),
            kind: NodeKind::File,
            name: added_path.to_string_lossy().into_owned(),
            path: added_path.clone(),
            range: None,
        });
        rolling_add.nodes.push(GraphNode {
            id: symbol_id.clone(),
            kind: NodeKind::Symbol(SymbolKind::Function),
            name: format!("added_{run}"),
            path: added_path,
            range: Some(SourceRange {
                start_byte,
                end_byte,
            }),
        });
        rolling_add.edges.push(GraphEdge {
            from: file_id,
            to: symbol_id,
            kind: EdgeKind::Contains,
            class: EvidenceClass::Extracted,
            references: Vec::new(),
        });
        recount(&mut rolling_add);
        let added =
            CodeGraph::from_snapshot(rolling_add.clone()).expect("graph with one added file");
        // Every stored path is unchanged; the added file is the one new document
        // pair. `unchanged` carries them so the save writes only the addition.
        let unchanged = base_paths.clone();
        let started = Instant::now();
        add_store
            .save_incremental(&added, "", &BTreeMap::new(), &unchanged)
            .expect("incremental add");
        millis(started)
    });
    stages.push(("save_add_one_file", p50(add)));

    let mut rolling_delete = prepared.clone();
    let delete = measure(runs, |run| {
        let target = file_path(workload.files - 1 - run);
        rolling_delete.nodes.retain(|node| node.path != target);
        let live: HashSet<NodeId> = rolling_delete
            .nodes
            .iter()
            .map(|node| node.id.clone())
            .collect();
        rolling_delete
            .edges
            .retain(|edge| live.contains(&edge.from) && live.contains(&edge.to));
        recount(&mut rolling_delete);
        let pruned =
            CodeGraph::from_snapshot(rolling_delete.clone()).expect("graph with one deleted file");
        let unchanged: BTreeSet<PathBuf> = rolling_delete
            .nodes
            .iter()
            .map(|node| node.path.clone())
            .collect();
        let started = Instant::now();
        delete_store
            .save_incremental(&pruned, "", &BTreeMap::new(), &unchanged)
            .expect("incremental delete");
        millis(started)
    });
    stages.push(("save_delete_one_file", p50(delete)));

    // ---- the incremental path is checked, not only timed -------------------
    mark("verify");
    // A stage that quietly fell back to a full save would still store the right
    // graph, so the counts are what separate "wrote the delta" from "rewrote
    // everything": one document per node and edge, plus the single manifest
    // document, and no second live copy after a refresh or an edit.
    let seed_documents = live_documents(&load_store);
    assert_eq!(
        seed_documents,
        nodes_and_edges + 1,
        "{}: a full save should hold one document per node and edge plus the manifest",
        workload.name
    );
    assert_eq!(
        live_documents(&refresh_store),
        seed_documents,
        "{}: a no-change refresh must not add a live copy",
        workload.name
    );
    assert_eq!(
        live_documents(&change_store),
        seed_documents,
        "{}: an incremental save must leave one live copy, not two",
        workload.name
    );
    assert_eq!(
        live_documents(&add_store),
        seed_documents + ADDED_DOCUMENTS_PER_RUN * (runs + 1),
        "{}: each incremental add should contribute a file node, a symbol node and one edge",
        workload.name
    );
    assert_store_matches(workload.name, "refresh_nochange", &refresh_store, &prepared);
    assert_store_matches(workload.name, "save_incremental", &change_store, &rolling);
    assert_store_matches(workload.name, "save_add_one_file", &add_store, &rolling_add);
    assert_store_matches(
        workload.name,
        "save_delete_one_file",
        &delete_store,
        &rolling_delete,
    );
    println!(
        "info {} verified refresh_nochange save_incremental save_add_one_file save_delete_one_file documents={seed_documents}",
        workload.name
    );

    // ---- compaction -------------------------------------------------------
    mark("compact");
    // The store folds the generation at the end of every save: an edit appends
    // a small segment next to the copy it supersedes, and those copies stay
    // live - every load decodes them - until a merge takes them in. The fixture
    // reproduces exactly that shape, one full generation plus the deltas
    // `COMPACTION_APPENDS` edits leave behind. Setup is unmeasured per run; the
    // stage is the merge itself, `Shard::merge` over every live segment - the
    // call the store's `compact_duplicate_copies` makes once the disk holds
    // twice its largest segment.
    let compact_store = GraphStore::new(directory.path().join("compact"), workspace);
    let compaction_edits: Vec<CodeGraph> = (1..=COMPACTION_APPENDS)
        .map(|edits| {
            let edited = edited_snapshot(&prepared, edits);
            CodeGraph::from_snapshot(edited).expect("edited compaction graph")
        })
        .collect();
    let mut compact_segments = 0u64;
    let mut compact_documents = 0u64;
    // The stage merges the shard by hand, so the store keeps its own merge
    // pass in the save: a pass handed to a background thread would fold the
    // very segments this stage opened, and the merge would fail on a file the
    // other thread already took in.
    codel::graph_store::set_background_merges(false);
    let compact = measure(runs, |run| {
        compact_store.remove().expect("clear compact store");
        compact_store.save(&graph).expect("seed compact store");
        for edited in &compaction_edits {
            compact_store.save(edited).expect("edit save");
        }
        let shard = Shard::open(compact_store.shard_dir()).expect("open compact shard");
        let snapshot = shard.snapshot();
        let ids: Vec<SegmentId> = snapshot
            .segments()
            .iter()
            .map(|meta| meta.id.clone())
            .collect();
        let segment_count = ids.len() as u64;
        let live = snapshot.live_docs() as u64;
        drop(snapshot);
        // The same call the store's `compact_duplicate_copies` makes once the
        // bytes on disk pass twice the largest segment: every live segment into
        // one, decoding every document the generation holds.
        let started = Instant::now();
        shard.merge(&ids).expect("compact merge");
        let elapsed = millis(started);
        drop(shard);
        if run > 0 {
            compact_segments = segment_count;
            compact_documents = live;
        }
        elapsed
    });
    assert!(
        compact_segments >= 2,
        "{}: the compaction fixture must leave more than one segment to merge, found {compact_segments}",
        workload.name
    );
    stages.push(("compact", p50(compact)));
    assert_store_matches(
        workload.name,
        "compact",
        &compact_store,
        &edited_snapshot(&prepared, COMPACTION_APPENDS),
    );
    // Back to what the app runs: the stages of the next workload must time a
    // save the way production hands it back, not one that folds its segments
    // before it returns.
    codel::graph_store::set_background_merges(true);

    let counts = vec![
        ("files", files_scanned),
        ("nodes", node_count),
        ("edges", edge_count),
        ("documents", node_count + edge_count),
        ("documents_read", documents_read),
        ("documents_written", node_count + edge_count),
        ("compact_segments", compact_segments),
        ("compact_documents", compact_documents),
    ];
    WorkloadResult {
        name: workload.name,
        stages,
        counts,
    }
}

/// Name the stage the timing lines that follow belong to.
///
/// `CODEL_TIMING=1` makes the store print a line per phase; the stages below
/// share one store each, and the seeds between them save too, so without a
/// marker a reader cannot tell which save a phase line came from.
fn mark(stage: &str) {
    if std::env::var_os("CODEL_TIMING").is_some() {
        eprintln!("codel-timing: stage {stage}");
    }
}

/// Time `body` `runs` times after one unmeasured warm-up run.
///
/// `run == 0` is the warm-up: the body still does the work (so the file cache
/// and allocator are warm) and decides for itself not to record a sample.
fn measure<F: FnMut(usize) -> f64>(runs: usize, mut body: F) -> Vec<f64> {
    let mut samples = Vec::with_capacity(runs);
    for run in 0..=runs {
        let elapsed = body(run);
        if run > 0 {
            samples.push(elapsed);
        }
    }
    samples
}

/// Median of the samples.
fn p50(mut samples: Vec<f64>) -> f64 {
    assert!(!samples.is_empty(), "a stage needs at least one sample");
    samples.sort_by(|left, right| left.total_cmp(right));
    let middle = samples.len() / 2;
    if samples.len().is_multiple_of(2) {
        (samples[middle - 1] + samples[middle]) / 2.0
    } else {
        samples[middle]
    }
}

/// Milliseconds since `started`, as a float so sub-millisecond stages do not
/// all print as zero.
fn millis(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

/// Workspace-relative path of one fixture file.
fn file_path(index: usize) -> PathBuf {
    PathBuf::from(format!("src/module_{index:05}.rs"))
}

/// Identity and range of one declaration in a fixture file.
fn symbol_node(workspace: WorkspaceId, path: &Path, slot: usize) -> (NodeId, usize, usize) {
    let start_byte = slot * 64;
    let end_byte = start_byte + 32;
    let id = SymbolId {
        workspace_id: workspace,
        path: path.to_path_buf(),
        start_byte,
        end_byte,
        kind: SymbolKind::Function,
    };
    (NodeId::symbol(&id), start_byte, end_byte)
}

/// Add one edge unless it self-loops or repeats a `(from, to, kind)` triple the
/// fixture already holds, so the counts are exact rather than deduplicated later.
fn push_edge(
    edges: &mut Vec<GraphEdge>,
    seen: &mut BTreeSet<(NodeId, NodeId, EdgeKind)>,
    from: &NodeId,
    to: &NodeId,
    kind: EdgeKind,
) {
    if from == to || !seen.insert((from.clone(), to.clone(), kind)) {
        return;
    }
    edges.push(GraphEdge {
        from: from.clone(),
        to: to.clone(),
        kind,
        class: EvidenceClass::Extracted,
        references: Vec::new(),
    });
}

/// A file index that is not `current`: cross-file edges are what make the
/// per-file cost differ from the per-node cost.
fn other_file(rng: &mut XorShift64, files: usize, current: usize) -> usize {
    let span = files.saturating_sub(1).max(1);
    (current + 1 + rng.below(span)) % files
}

/// Deterministic xorshift64: the fixtures must be identical on every run and
/// every host, and `rand` is not a dependency of this crate.
struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next(&mut self) -> u64 {
        let mut state = self.0;
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        self.0 = state;
        state
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

/// A graph over `workload`'s files, in the shape the graph store tests use: one
/// file node per path, one declaration node per symbol, a contains edge from the
/// file to each of its declarations, and the import/call edges the workload asks
/// for.
fn snapshot_for(workload: &Workload, workspace: WorkspaceId) -> GraphSnapshot {
    let mut nodes: Vec<GraphNode> = Vec::new();
    let mut edges: Vec<GraphEdge> = Vec::new();
    let mut seen: BTreeSet<(NodeId, NodeId, EdgeKind)> = BTreeSet::new();
    let mut symbols: Vec<Vec<NodeId>> = Vec::with_capacity(workload.files);
    let mut rng = XorShift64::new(0x0464_5eed);

    for file in 0..workload.files {
        let path = file_path(file);
        let file_id = NodeId::file(&path);
        nodes.push(GraphNode {
            id: file_id.clone(),
            kind: NodeKind::File,
            name: path.to_string_lossy().into_owned(),
            path: path.clone(),
            range: None,
        });
        let mut slots: Vec<NodeId> = Vec::with_capacity(workload.symbols_per_file);
        for slot in 0..workload.symbols_per_file {
            let (symbol_id, start_byte, end_byte) = symbol_node(workspace, &path, slot);
            nodes.push(GraphNode {
                id: symbol_id.clone(),
                kind: NodeKind::Symbol(SymbolKind::Function),
                name: format!("f{file}_{slot}"),
                path: path.clone(),
                range: Some(SourceRange {
                    start_byte,
                    end_byte,
                }),
            });
            if seen.insert((file_id.clone(), symbol_id.clone(), EdgeKind::Contains)) {
                edges.push(GraphEdge {
                    from: file_id.clone(),
                    to: symbol_id.clone(),
                    kind: EdgeKind::Contains,
                    class: EvidenceClass::Extracted,
                    references: Vec::new(),
                });
            }
            slots.push(symbol_id);
        }
        symbols.push(slots);
    }

    // Import edges land on a declaration of another file; call edges join two
    // declarations, which is what makes the dense workload dense in edges.
    for (file, slots) in symbols.iter().enumerate() {
        let file_id = NodeId::file(&file_path(file));
        for _ in 0..workload.imports_per_file {
            let target_file = other_file(&mut rng, workload.files, file);
            let target_slot = rng.below(workload.symbols_per_file);
            push_edge(
                &mut edges,
                &mut seen,
                &file_id,
                &symbols[target_file][target_slot],
                EdgeKind::Imports,
            );
        }
        for symbol in slots {
            for _ in 0..workload.calls_per_symbol {
                let target_file = other_file(&mut rng, workload.files, file);
                let target_slot = rng.below(workload.symbols_per_file);
                push_edge(
                    &mut edges,
                    &mut seen,
                    symbol,
                    &symbols[target_file][target_slot],
                    EdgeKind::Calls,
                );
            }
        }
    }

    let mut snapshot = GraphSnapshot {
        workspace_id: workspace.to_string(),
        nodes,
        edges,
        coverage: GraphCoverage::default(),
        source_digest: String::new(),
        metadata: BTreeMap::new(),
    };
    recount(&mut snapshot);
    snapshot
}

/// Recount the coverage a snapshot must carry to validate.
fn recount(snapshot: &mut GraphSnapshot) {
    let mut files = 0usize;
    let mut symbols = 0usize;
    for node in &snapshot.nodes {
        match node.kind {
            NodeKind::File => files += 1,
            NodeKind::Symbol(_) => symbols += 1,
        }
    }
    snapshot.coverage = GraphCoverage {
        symbols,
        files,
        edges: snapshot.edges.len(),
        ..GraphCoverage::default()
    };
}

/// Write a deterministic Rust source tree of `workload.files` files and answer
/// its file count.
fn write_source_tree(root: &Path, workload: &Workload) {
    let source = root.join("src");
    fs::create_dir_all(&source).expect("source directory");
    for file in 0..workload.files {
        let mut body = String::from("// benchmark fixture\n");
        let imported = (file + 1) % workload.files;
        body.push_str(&format!("use crate::module_{imported:05};\n\n"));
        for slot in 0..workload.symbols_per_file {
            body.push_str(&format!(
                "pub fn f{file}_{slot}(value: u32) -> u32 {{\n    value.wrapping_add({slot})\n}}\n\n"
            ));
        }
        fs::write(source.join(format!("module_{file:05}.rs")), body).expect("source file");
    }
}

/// `base` with the symbols of its first `edits` files renamed.
///
/// Saving one edit after another appends one small segment per edit, which is
/// the layout a merge has work to do on.
fn edited_snapshot(base: &GraphSnapshot, edits: usize) -> GraphSnapshot {
    let mut edited = base.clone();
    for edit in 0..edits {
        let target = file_path(edit);
        for node in &mut edited.nodes {
            if node.path == target && matches!(node.kind, NodeKind::Symbol(_)) {
                node.name = format!("compacted_{edit}");
            }
        }
    }
    edited
}

/// Name of the stored field carrying a document's content fingerprint.
///
/// Mirrors `graph_store::FINGERPRINT_FIELD`, which is private: the bench reads
/// the same wire format the store writes.
const STORED_FINGERPRINT_FIELD: &str = "f";

/// 64-bit FNV-1a offset basis, as the store's digest folds with it.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

/// 64-bit FNV-1a prime.
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// One document's contribution to a generation digest.
///
/// Copies `graph_store::document_digest_of`, which is private and has no public
/// seam to time: the id is folded with FNV-1a, mixed with the fingerprint, and
/// the contributions are summed. Same inputs and same arithmetic, so the stage
/// it times is the check a load pays for - every live id through a hash.
fn document_digest(id: &str, fingerprint: u64) -> u64 {
    let mut hash = FNV_OFFSET;
    for byte in id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    // SplitMix64 finalizer: the sum must spread, not be biased low.
    let mut value = hash ^ fingerprint;
    value ^= value >> 30;
    value = value.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value ^= value >> 27;
    value = value.wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

/// Live documents in a store's graph shard, the manifest document included.
fn live_documents(store: &GraphStore) -> usize {
    Shard::open(store.shard_dir())
        .expect("open graph shard")
        .snapshot()
        .live_docs()
}

/// Reload a store and check it holds exactly the graph it should: the
/// incremental save wrote the delta, and dropped what the delta dropped.
fn assert_store_matches(workload: &str, stage: &str, store: &GraphStore, expected: &GraphSnapshot) {
    let (loaded, _, _) = store
        .load_with_metadata()
        .expect("reload store")
        .expect("store present");
    assert_eq!(
        loaded.nodes().count(),
        expected.nodes.len(),
        "{workload} {stage}: node count after reload"
    );
    assert_eq!(
        loaded.edges().len(),
        expected.edges.len(),
        "{workload} {stage}: edge count after reload"
    );
}

/// A map of counts rendered as `key=value` pairs.
fn counts_line(counts: &[(&'static str, u64)]) -> String {
    counts
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The baseline document this bench writes.
fn baseline_document(results: &[WorkloadResult]) -> Value {
    let workloads: Vec<Value> = results
        .iter()
        .map(|result| {
            let mut stages = serde_json::Map::new();
            for (stage, p50_ms) in &result.stages {
                stages.insert(
                    (*stage).to_owned(),
                    serde_json::json!({ "p50_ms": round3(*p50_ms) }),
                );
            }
            let mut counts = serde_json::Map::new();
            for (key, value) in &result.counts {
                counts.insert((*key).to_owned(), serde_json::json!(value));
            }
            serde_json::json!({
                "name": result.name,
                "counts": Value::Object(counts),
                "stages": Value::Object(stages),
            })
        })
        .collect();
    serde_json::json!({
        "generated_at": utc_date_now(),
        "host": {
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        },
        "workloads": workloads,
    })
}

/// Three decimals: enough for a millisecond number, short enough to diff.
fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// The calendar date in UTC, `YYYY-MM-DD`.
///
/// `chrono` is not a dependency of this bench on purpose, and a baseline date
/// must not depend on the host's zone, so this is the days-to-civil conversion
/// over the UTC epoch seconds.
fn utc_date_now() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let (year, month, day) = civil_from_days((seconds / 86_400) as i64);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Days since 1970-01-01 to `(year, month, day)`, after Howard Hinnant's
/// `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_position = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_position + 2) / 5 + 1) as u32;
    let month = if month_position < 10 {
        month_position + 3
    } else {
        month_position - 9
    } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// The baseline previously written, if it can be read.
fn read_baseline(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// The baseline median for one workload stage.
fn baseline_stage(baseline: &Value, workload: &str, stage: &str) -> Option<f64> {
    baseline
        .get("workloads")?
        .as_array()?
        .iter()
        .find(|entry| entry.get("name").and_then(Value::as_str) == Some(workload))?
        .get("stages")?
        .get(stage)?
        .get("p50_ms")?
        .as_f64()
}
