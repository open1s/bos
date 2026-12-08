//! End-to-end: parse → rewrite → plan → execute against a real shard.
//!
//! These tests take the query DSL out of the type system and onto a segment
//! the storage engine wrote, which is the only way to know the two halves of
//! the clone actually meet: a plan that compiles but scores the wrong documents
//! is invisible to unit tests on either side alone.

use std::sync::Arc;

use codel::query::schema::{Field, FieldKind, Schema};
use codel::query::shards::{ShardSearcher, search_snapshot};
use codel::query::{
    ExecutionPlan, QueryError, QueryNode, SearchResult, parse_request, plan_query, rewrite,
};
use codel::storage::shard::Shard;
use serde_json::{Value, json};
use tempfile::TempDir;

/// A shard with three documents spread over two segments.
fn fixture() -> (TempDir, Arc<codel::storage::shard::ShardSnapshot>) {
    let dir = tempfile::tempdir().expect("temp dir");
    let shard = Shard::open(dir.path()).expect("open shard");

    shard
        .append(vec![
            (
                "a".to_string(),
                json!({
                    "text": "The borrow checker rejects aliasing mutable references",
                    "path": "src/borrow.rs",
                    "score": 9,
                    "meta": { "lang": "rust" }
                }),
            ),
            (
                "b".to_string(),
                json!({
                    "text": "Garbage collection pauses the whole runtime",
                    "path": "src/gc.rs",
                    "score": 4,
                    "meta": { "lang": "go" }
                }),
            ),
        ])
        .expect("first append");

    // A second append publishes a second segment, so the fan-out and the
    // cross-segment merge are exercised, not just one segment in isolation.
    shard
        .append(vec![(
            "c".to_string(),
            json!({
                "text": "Borrow and lifetime elision in the borrow checker",
                "path": "src/lifetimes.md",
                "score": 7,
                "meta": { "lang": "rust" }
            }),
        )])
        .expect("second append");

    let snapshot = shard.snapshot();
    assert_eq!(snapshot.segments().len(), 2, "fixture needs two segments");
    (dir, snapshot)
}

fn schema() -> Schema {
    Schema::from_fields([
        Field::new("text", FieldKind::Text),
        Field::new("path", FieldKind::Keyword),
        Field::new("score", FieldKind::Numeric),
        Field::new("meta.lang", FieldKind::Keyword),
    ])
}

/// Parse and plan one request body the way the REST layer would.
fn plan(body: Value) -> (codel::query::SearchRequest, ExecutionPlan) {
    let request = parse_request(&body).expect("parse");
    let optimised = rewrite(request.query.clone());
    let plan = plan_query(optimised, &schema()).expect("plan");
    (request, plan)
}

fn run(snapshot: &Arc<codel::storage::shard::ShardSnapshot>, body: Value) -> SearchResult {
    let (_request, plan) = plan(body);
    search_snapshot(Arc::clone(snapshot), &plan, 0, 10).expect("search")
}

fn ids(result: &SearchResult) -> Vec<String> {
    result.hits.iter().map(|hit| hit.id.clone()).collect()
}

#[test]
fn match_all_returns_every_live_document() {
    let (_dir, snapshot) = fixture();
    let result = run(&snapshot, json!({ "query": { "match_all": {} } }));
    assert_eq!(result.total.value, 3);
    assert_eq!(ids(&result), ["a", "b", "c"]);
}

#[test]
fn match_scores_documents_that_share_the_term() {
    let (_dir, snapshot) = fixture();
    let result = run(
        &snapshot,
        json!({ "query": { "match": { "text": "checker" } } }),
    );
    let mut found = ids(&result);
    found.sort();
    assert_eq!(found, ["a", "c"]);
    assert_eq!(result.total.value, 2);
    // Every hit carries a positive BM25 score and a resolvable source.
    assert!(result.hits.iter().all(|hit| hit.score > 0.0));
    assert!(result.hits.iter().all(|hit| hit.source.is_object()));
}

#[test]
fn match_with_and_operator_requires_every_token() {
    let (_dir, snapshot) = fixture();
    let result = run(
        &snapshot,
        json!({ "query": { "match": { "text": { "query": "runtime garbage", "operator": "and" } } } }),
    );
    assert_eq!(ids(&result), ["b"]);
}

#[test]
fn match_phrase_requires_adjacency() {
    let (_dir, snapshot) = fixture();
    let adjacent = run(
        &snapshot,
        json!({ "query": { "match_phrase": { "text": "borrow checker" } } }),
    );
    let mut found = ids(&adjacent);
    found.sort();
    assert_eq!(found, ["a", "c"], "both documents say \"borrow checker\"");

    // Same two words, wrong order: a phrase query must not match.
    let reversed = run(
        &snapshot,
        json!({ "query": { "match_phrase": { "text": "checker borrow" } } }),
    );
    assert!(reversed.hits.is_empty(), "phrase order must be respected");
}

#[test]
fn term_matches_a_keyword_field_exactly() {
    let (_dir, snapshot) = fixture();
    let result = run(
        &snapshot,
        json!({ "query": { "term": { "path": "src/gc.rs" } } }),
    );
    assert_eq!(ids(&result), ["b"]);
}

#[test]
fn range_filters_numeric_fields() {
    let (_dir, snapshot) = fixture();
    let result = run(
        &snapshot,
        json!({ "query": { "range": { "score": { "gte": 7 } } } }),
    );
    let mut found = ids(&result);
    found.sort();
    assert_eq!(found, ["a", "c"]);
}

#[test]
fn prefix_and_wildcard_walk_the_same_values() {
    let (_dir, snapshot) = fixture();
    let prefixed = run(
        &snapshot,
        json!({ "query": { "prefix": { "path": "src/borrow" } } }),
    );
    assert_eq!(ids(&prefixed), ["a"]);

    let wildcarded = run(
        &snapshot,
        json!({ "query": { "wildcard": { "path": "src/*.md" } } }),
    );
    assert_eq!(ids(&wildcarded), ["c"]);
}

#[test]
fn exists_and_ids_target_what_they_name() {
    let (_dir, snapshot) = fixture();
    let exists = run(
        &snapshot,
        json!({ "query": { "exists": { "field": "meta.lang" } } }),
    );
    assert_eq!(exists.total.value, 3);

    let lookup = run(
        &snapshot,
        json!({ "query": { "ids": { "values": ["a", "c", "missing"] } } }),
    );
    let mut found = ids(&lookup);
    found.sort();
    assert_eq!(found, ["a", "c"]);
}

#[test]
fn bool_combines_must_should_and_must_not() {
    let (_dir, snapshot) = fixture();
    let result = run(
        &snapshot,
        json!({ "query": { "bool": {
            "must": [{ "match": { "text": "borrow" } }],
            "should": [{ "term": { "meta.lang": "rust" } }],
            "must_not": [{ "term": { "path": "src/borrow.rs" } }],
            "minimum_should_match": 1
        } } }),
    );
    assert_eq!(ids(&result), ["c"]);
}

#[test]
fn bool_filter_clause_does_not_add_score() {
    let (_dir, snapshot) = fixture();
    let filtered = run(
        &snapshot,
        json!({ "query": { "bool": {
            "must": [{ "match": { "text": "borrow" } }],
            "filter": [{ "term": { "meta.lang": "rust" } }]
        } } }),
    );
    let unfiltered = run(
        &snapshot,
        json!({ "query": { "match": { "text": "borrow" } } }),
    );
    let mut filtered_ids = ids(&filtered);
    filtered_ids.sort();
    let mut unfiltered_ids = ids(&unfiltered);
    unfiltered_ids.sort();
    assert_eq!(filtered_ids, ["a", "c"]);
    assert_eq!(unfiltered_ids, ["a", "c"]);
    // Scores are identical because the filter clause contributes nothing.
    for id in &filtered_ids {
        let scored = filtered.hits.iter().find(|hit| &hit.id == id).unwrap();
        let baseline = unfiltered.hits.iter().find(|hit| &hit.id == id).unwrap();
        assert_eq!(scored.score, baseline.score);
    }
}

#[test]
fn paging_splits_the_score_ordered_run() {
    let (_dir, snapshot) = fixture();
    let (_request, plan) = plan(json!({ "query": { "match": { "text": "borrow" } } }));
    let searcher = ShardSearcher::new(Arc::clone(&snapshot));
    let first = searcher.search(&plan, 0, 1, &[]).expect("page one");
    let second = searcher.search(&plan, 1, 1, &[]).expect("page two");
    assert_eq!(first.total.value, 2);
    assert_eq!(second.total.value, 2);
    assert_eq!(first.hits.len(), 1);
    assert_eq!(second.hits.len(), 1);
    assert_ne!(first.hits[0].id, second.hits[0].id);
    assert!(first.hits[0].score >= second.hits[0].score);
}

#[test]
fn deletes_disappear_from_results() {
    let dir = tempfile::tempdir().expect("temp dir");
    let shard = Shard::open(dir.path()).expect("open shard");
    shard
        .append(vec![
            ("a".to_string(), json!({ "text": "borrow checker" })),
            ("b".to_string(), json!({ "text": "borrow checker" })),
        ])
        .expect("append");
    shard.delete(vec!["a".to_string()]).expect("delete");

    let result = search_snapshot(
        shard.snapshot(),
        &plan(json!({ "query": { "match": { "text": "borrow" } } })).1,
        0,
        10,
    )
    .expect("search");
    assert_eq!(ids(&result), ["b"]);
    assert_eq!(result.total.value, 1);
}

#[test]
fn merged_segments_score_against_one_document_space() {
    let dir = tempfile::tempdir().expect("temp dir");
    let shard = Shard::open(dir.path()).expect("open shard");
    shard
        .append(vec![("a".to_string(), json!({ "text": "alpha beta" }))])
        .expect("append one");
    shard
        .append(vec![("b".to_string(), json!({ "text": "alpha gamma" }))])
        .expect("append two");
    let segments: Vec<String> = shard
        .snapshot()
        .segments()
        .iter()
        .map(|segment| segment.id.clone())
        .collect();
    assert_eq!(segments.len(), 2);
    shard.merge(&segments).expect("merge");

    let snapshot = shard.snapshot();
    assert_eq!(snapshot.segments().len(), 1, "merge collapses segments");
    let result = search_snapshot(
        snapshot,
        &plan(json!({ "query": { "match": { "text": "alpha" } } })).1,
        0,
        10,
    )
    .expect("search");
    assert_eq!(result.total.value, 2);
}

#[test]
fn constant_score_and_boost_reshape_scores() {
    let (_dir, snapshot) = fixture();
    let constant = run(
        &snapshot,
        json!({ "query": { "constant_score": { "filter": { "match": { "text": "borrow" } }, "boost": 2.5 } } }),
    );
    assert_eq!(constant.hits.len(), 2);
    assert!(
        constant
            .hits
            .iter()
            .all(|hit| (hit.score - 2.5).abs() < f32::EPSILON),
        "constant_score must emit its configured score: {:?}",
        constant
            .hits
            .iter()
            .map(|hit| hit.score)
            .collect::<Vec<_>>()
    );

    let boosted = run(
        &snapshot,
        json!({ "query": { "bool": {
            "must": [{ "match": { "text": "borrow" } }],
            "boost": 3.0
        } } }),
    );
    let plain = run(
        &snapshot,
        json!({ "query": { "match": { "text": "borrow" } } }),
    );
    for hit in &boosted.hits {
        let baseline = plain.hits.iter().find(|other| other.id == hit.id).unwrap();
        assert!((hit.score - baseline.score * 3.0).abs() <= f32::EPSILON * 8.0);
    }
}

#[test]
fn match_none_is_empty_and_total_is_exact() {
    let (_dir, snapshot) = fixture();
    let result = run(&snapshot, json!({ "query": { "match_none": {} } }));
    assert!(result.hits.is_empty());
    assert_eq!(result.total.value, 0);
}

#[test]
fn vector_plans_are_refused_not_silently_empty() {
    let (_dir, snapshot) = fixture();
    let searcher = ShardSearcher::new(Arc::clone(&snapshot));
    let plan = ExecutionPlan::VectorScan {
        field: "embedding".to_string(),
        vector: vec![0.1, 0.2],
        k: 5,
        filter: None,
        cost: 1.0,
    };
    match searcher.search(&plan, 0, 10, &[]) {
        Err(QueryError::UnsupportedPlan(message)) => {
            assert!(
                message.contains("embedding"),
                "message names the field: {message}"
            );
        }
        other => panic!("expected UnsupportedPlan, got {other:?}"),
    }
}

#[test]
fn nested_bool_and_nested_source_paths_work() {
    let (_dir, snapshot) = fixture();
    // Dotted path into a nested object, plus a nested bool.
    let result = run(
        &snapshot,
        json!({ "query": { "bool": { "must": [
            { "bool": { "should": [
                { "term": { "meta.lang": "go" } },
                { "term": { "path": "src/lifetimes.md" } }
            ] } }
        ] } } }),
    );
    let mut found = ids(&result);
    found.sort();
    assert_eq!(found, ["b", "c"]);
}

#[test]
fn plan_shape_matches_the_query_type() {
    // Guards the planner/executor seam: the executor only understands plans,
    // so the mapping from a parsed query to a plan node must stay stable.
    assert!(matches!(
        plan(json!({ "query": { "match_all": {} } })).1,
        ExecutionPlan::MatchAll
    ));
    assert!(matches!(
        plan(json!({ "query": { "term": { "path": "x" } } })).1,
        ExecutionPlan::FtsScan { .. }
    ));
    assert!(matches!(
        plan(json!({ "query": { "range": { "score": { "gte": 1 } } } })).1,
        ExecutionPlan::RangeScan { .. }
    ));
    let (_request, bool_plan) = plan(json!({ "query": { "bool": {
        "must": [{ "match": { "text": "a" } }],
        "should": [{ "match": { "text": "b" } }]
    } } }));
    assert!(
        matches!(bool_plan, ExecutionPlan::BoolCombine { .. }),
        "a two-clause bool must stay a BoolCombine, got {bool_plan:?}"
    );
    // The parsed query is still available for `_source`/`size` handling.
    let (request, _plan) = plan(json!({ "query": { "match_all": {} }, "size": 3 }));
    assert_eq!(request.size, 3);
    assert!(matches!(request.query, QueryNode::MatchAll));
}
