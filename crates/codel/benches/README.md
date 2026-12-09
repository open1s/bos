# Codel index/persistence pipeline baseline (issue #464)

`benches/pipeline.rs` is a `harness = false` benchmark: no criterion, no
nightly, no new dependencies. It builds its fixtures under a `tempfile` temp
directory, drives only the crate's public API, and prints one line per stage:

```text
bench <workload> <stage> p50 <ms>
```

`crates/codel/benches/baseline.json` holds the checked-in medians that later
changes are compared against.

## Running

```sh
cargo bench -p codel --bench pipeline                       # compare to the baseline
CODEL_BENCH_WRITE_BASELINE=1 cargo bench -p codel --bench pipeline   # rewrite it
CODEL_BENCH_RUNS=9 cargo bench -p codel --bench pipeline    # more samples
CODEL_BENCH_WORKLOAD=small cargo bench -p codel --bench pipeline     # one workload
```

Every stage is the median of `CODEL_BENCH_RUNS` runs (default and floor: 5)
after one unmeasured warm-up run, so the page cache is warm and a stage's first
segment decode does not set the number.

Comparison prints `delta <pct>%` against `baseline.json` and marks a stage
`regression` when it is more than 25% slower. The bench still exits 0: a
regression on a shared or loaded machine is a prompt to look, not a build
failure. A stage with no baseline entry prints its number without a delta, so a
newly added stage is visible rather than silently skipped.

The threshold is 25% because five samples of one stage on the same host spread
by about ten percent: back-to-back `small` runs have put `refresh_nochange` at
-13% and `save_full` at +9% against the same baseline. A tighter marker would
report that noise, and a marker that cries wolf is one nobody reads. Treat a
sub-25% delta as unchanged, and re-take the baseline after a real change lands.

`baseline.json` records the host (`os`, `arch`) and the UTC date it was taken.
Numbers from different hardware or operating systems are not comparable; re-take
the baseline on the host you intend to watch, and treat a cross-host delta as
noise.

## Workloads

| workload | files | declarations/file | import edges/file | call edges/declaration |
|----------|-------|-------------------|-------------------|------------------------|
| `small`  | 500   | 3                 | 2                 | 0                      |
| `medium` | 5 000 | 3                 | 2                 | 0                      |
| `dense`  | 1 000 | 12                | 4                 | 2                      |

File count alone is not a descriptor: `dense` has a fifth of `medium`'s files
with four times the declarations per file and call edges on top, so per-file and
per-node costs are separate numbers. The graph carries one file node per path,
one symbol node per declaration, a `contains` edge per declaration, and the
import/call edges above. The cold-index tree is real Rust source on disk with the
same file and declaration counts, so the parse stage works on real parser input.

## Stages

| stage | what it measures |
|-------|------------------|
| `cold_index` | walk, read and parse the tree, build symbol candidates, build the graph |
| `cold_index_parse` | the walk/read/parse part of `cold_index` |
| `cold_index_graph_build` | `build_symbol_candidates` + `CodeGraph::build` |
| `save_full` | a full save into a store emptied first, so the number is a real publish |
| `load_total` | `GraphStore::load_with_metadata` on a warm store |
| `load_open` | `Shard::open` of the graph shard, i.e. the manifest read |
| `load_decode` | every live document decoded out of its segment |
| `load_reconcile` | the live-set merge: the newest copy per document id across segments |
| `load_reconstruct` | `CodeGraph::from_snapshot` over the loaded snapshot |
| `load_validate` | the digest check: every live id folded with its stored fingerprint |
| `refresh_nochange` | a save that finds nothing changed: every stored path is named unchanged |
| `save_incremental` | a save of one changed file with every other path carried |
| `save_add_one_file` | a save that adds one file, its declaration and the `contains` edge |
| `save_delete_one_file` | a save that drops one file and every edge that touched it |
| `compact` | merging every live segment into one, the fold the store runs when a save finds twice its largest segment on disk |

### What the load stages add up to

A load is one call, `load_with_metadata`, and only part of it has a public seam.
`load_open`, `load_decode` and `load_reconcile` are timed directly.
`load_reconstruct` times `CodeGraph::from_snapshot` over the same snapshot the
load builds. `load_validate` repeats the store's digest check
(`document_digest_of`, which is private) over the rows the load folds: FNV-1a
over the document id, mixed with the fingerprint the document carries, summed
with wrapping addition. Same inputs, same arithmetic, timed on its own pass.

`load_total` is therefore **not** the sum of the five: each stage pays for its
own pass over the shard, and the load itself reads it once. The stages say what
each part of a load costs; `load_total` says what a load costs.

### Why compaction merges every segment

`GraphStore` runs the merge policy at the end of every save, so a store that has
only ever been saved has little left to compact - after eight edits the fixture
shard holds three segments. The stage builds the multi-segment state a
re-indexed workspace leaves behind: one full generation, then eight saves that
each rewrite one file, every one of them appending a segment next to the copy it
supersedes. The timed call is then `Shard::merge` over every live segment, which
is exactly what the store's `compact_duplicate_copies` runs once the bytes on
disk pass twice the largest segment. Setup is unmeasured per run; the merge is
the stage. The `counts` line reports `compact_segments` (how many segments were
folded) and `compact_documents` (how many documents the merge decoded), so a
fixture that stops producing segments shows up in the numbers rather than as an
inexplicably fast stage. The merged store is reloaded afterwards and checked
against the graph it should hold.

## What the numbers do and do not cover

- Counts are printed per workload (`info <workload> counts ...`): files scanned,
  nodes, edges, documents written by a full save, documents read by a load, and
  the segments and documents the compaction stage folded.
- The fixtures are deterministic (a seeded xorshift64, sorted insertion, no
  randomness at run time), so two runs on one host differ by timing only.
- Everything runs on a local temp directory: page-cache behaviour is measured,
  disk flushes and network filesystems are not.
- The dense workload is dense in nodes and edges, not in source bytes; a
  corpus that is slow because its files are large is a different measurement.
