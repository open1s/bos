//! Throwaway probe: drive a real graph store save/load so `CODEL_TIMING=1`
//! names the phase costs on a store of the size the app actually holds.
//!
//! ```sh
//! CODEL_TIMING=1 cargo run -q -p codel --example store_probe -- <store-root> <workspace-id> patch
//! ```
//!
//! Modes: `load`, `patch` (extend the generation, one path re-stored), `full`
//! (drop the side-car so the save cannot extend, which is the path that reads
//! the stored fingerprints).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use codel::WorkspaceId;
use codel::graph_store::GraphStore;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let root = PathBuf::from(&args[1]);
    let workspace_id: WorkspaceId = args[2].parse().expect("workspace id");
    let mode = args[3].as_str();
    let store = GraphStore::new(root.clone(), workspace_id);

    let started = std::time::Instant::now();
    let loaded = store.load_with_metadata().expect("load");
    let Some((graph, digest, metadata)) = loaded else {
        panic!("no stored graph under {}", root.display());
    };
    eprintln!("probe: load {} ms", started.elapsed().as_millis());
    eprintln!(
        "probe: nodes {} edges {}",
        graph.nodes().count(),
        graph.edges().len()
    );
    if mode == "diag" {
        let shard = codel::storage::shard::Shard::open(store.shard_dir()).expect("shard");
        let snapshot = shard.snapshot();
        eprintln!("probe: shard live_docs {}", snapshot.live_docs());
        let started = std::time::Instant::now();
        let fingerprints = snapshot.numeric_values("f").expect("fingerprints");
        eprintln!(
            "probe: f-column scan {} rows in {} ms",
            fingerprints.len(),
            started.elapsed().as_millis()
        );
        let started = std::time::Instant::now();
        let _ = snapshot.live_docs();
        eprintln!(
            "probe: live_docs rebuilt in {} ms",
            started.elapsed().as_millis()
        );
        let distinct: std::collections::HashSet<&std::path::Path> =
            graph.nodes().map(|node| node.path.as_path()).collect();
        eprintln!("probe: distinct node paths {}", distinct.len());
        let sidecar = store.workspace_dir().join("graph.generation.json");
        let text = std::fs::read_to_string(&sidecar).expect("sidecar");
        let value: serde_json::Value = serde_json::from_str(&text).expect("json");
        eprintln!(
            "probe: sidecar generation {} document_count {} paths {}",
            value["shard_generation"],
            value["manifest"]["document_count"],
            value["manifest"]["paths"]
                .as_object()
                .map_or(0, serde_json::Map::len)
        );
        return;
    }

    let mut metadata = metadata;
    metadata.insert("probe".to_owned(), "1".to_owned());
    match mode {
        "load" => {}
        "patch" => {
            // Every path but one is byte-identical to what the shard holds: the
            // shape of a one-file edit.
            let mut unchanged: BTreeSet<PathBuf> = graph.nodes().map(|n| n.path.clone()).collect();
            let changed = unchanged.pop_first().expect("at least one path");
            eprintln!("probe: patch re-stores {}", changed.display());
            let started = std::time::Instant::now();
            store
                .save_incremental(&graph, &digest, &metadata, &unchanged)
                .expect("patch save");
            eprintln!("probe: patch save {} ms", started.elapsed().as_millis());
        }
        "refresh" => {
            // Nothing changed: every path is the one the shard already holds.
            let unchanged: BTreeSet<PathBuf> = graph.nodes().map(|n| n.path.clone()).collect();
            eprintln!("probe: refresh carries {} paths", unchanged.len());
            let started = std::time::Instant::now();
            store
                .save_incremental(&graph, &digest, &metadata, &unchanged)
                .expect("refresh save");
            eprintln!("probe: refresh save {} ms", started.elapsed().as_millis());
        }
        "full" => {
            // The side-car is what lets a save extend the published generation;
            // without it the save re-publishes the whole graph over the shard
            // it already holds, which is the fingerprint-scan path.
            let sidecar = store.workspace_dir().join("graph.generation.json");
            let _ = std::fs::remove_file(&sidecar);
            let started = std::time::Instant::now();
            store
                .save_with_digest_and_metadata(&graph, &digest, &BTreeMap::from_iter(metadata))
                .expect("full save");
            eprintln!("probe: full save {} ms", started.elapsed().as_millis());
        }
        other => panic!("unknown mode {other}"),
    }
}
