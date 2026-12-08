//! A concrete [`crate::query::planner::ExecutionPlan`] executor over codel's
//! own shard — the reference implementation of the query-DSL contract.
//!
//! ## What this layer is
//!
//! xerj splits query execution in two: a `SegmentExecutor` per segment and a
//! top-level fan-out that merges per-segment top-K heaps. codel's shard already
//! has both halves of the storage side — segments in the manifest, a version
//! map, and a delete table ([`ShardSnapshot`]). This module supplies the
//! execution half over that storage: it resolves the live documents of one
//! snapshot, partitions them by the segment their newest copy lives in (so the
//! BM25 statistics and the fan-out/merge stay per-segment, exactly like the
//! original), and runs the plan tree.
//!
//! ## Scoring
//!
//! Field text is analysed with [`crate::model::tokenize`] — the same analyzer
//! the lexical index uses — and scored with [`Bm25Scorer`], with document
//! frequencies computed per segment. A document is a JSON object in
//! `_source`; a field name is a dotted path (`text`, `meta.lang`).
//!
//! ## Deliberately unsupported
//!
//! [`ExecutionPlan::VectorScan`] and [`ExecutionPlan::SemanticScan`] are
//! refused with [`QueryError::UnsupportedPlan`]: codel's segments store text
//! and nothing else, so there is no HNSW graph to scan and no embedding to
//! derive. Refusing is the honest answer — silently returning no hits would
//! read as "no document matched".

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use serde_json::Value;

use crate::bm25::Bm25Scorer;
use crate::model::tokenize;
use crate::query::ast::{FusionStrategy, MinShouldMatch};
use crate::query::error::{QueryError, Result};
use crate::query::executor::{Hit, SearchResult, TotalHits, TotalHitsRelation, merge_hits};
use crate::query::planner::ExecutionPlan;
use crate::query::sort::SortField;
use crate::storage::shard::{ShardSnapshot, StoredDoc};

/// Runs planned queries against one published [`ShardSnapshot`].
///
/// Holding a snapshot means the search sees a consistent generation even while
/// writes publish newer ones — the query never has to re-check the manifest.
pub struct ShardSearcher {
    snapshot: Arc<ShardSnapshot>,
}

impl ShardSearcher {
    /// Bind a searcher to a snapshot.
    #[must_use]
    pub fn new(snapshot: Arc<ShardSnapshot>) -> Self {
        Self { snapshot }
    }

    /// The snapshot this searcher reads.
    #[must_use]
    pub fn snapshot(&self) -> &Arc<ShardSnapshot> {
        &self.snapshot
    }

    /// Execute `plan` and return the `from..from + size` page.
    ///
    /// # Errors
    ///
    /// [`QueryError::Storage`] when a segment cannot be read, and
    /// [`QueryError::UnsupportedPlan`] for vector/semantic plans.
    pub fn search(
        &self,
        plan: &ExecutionPlan,
        from: usize,
        size: usize,
        sort_fields: &[SortField],
    ) -> Result<SearchResult> {
        let started = Instant::now();

        // Refuse plan shapes no segment of this index can answer, before
        // scanning anything: an empty result would be indistinguishable from
        // "nothing matched".
        reject_unsupported(plan)?;

        let live = self
            .snapshot
            .live_documents()
            .map_err(|error| QueryError::Storage(error.to_string()))?;

        // Group by the segment holding each document's newest copy, so BM25
        // document frequencies are segment-local and the merge sees one
        // pre-sorted run per segment.
        let mut groups: BTreeMap<String, Vec<StoredDoc>> = BTreeMap::new();
        for doc in live {
            let segment = self
                .snapshot
                .locate(&doc.id)
                .map(|location| location.segment)
                .unwrap_or_default();
            groups.entry(segment).or_default().push(doc);
        }

        let fields = plan_fields(plan);
        let page = from.saturating_add(size);
        let mut total = 0_u64;
        let mut max_score: Option<f32> = None;
        let mut runs = Vec::with_capacity(groups.len());

        for docs in groups.into_values() {
            let index = SegmentIndex::new(docs, &fields);
            let scores = index.run(plan)?;
            let mut hits = Vec::new();
            for (position, score) in scores.into_iter().enumerate() {
                let Some(score) = score else { continue };
                total += 1;
                max_score = Some(max_score.map_or(score, |best: f32| best.max(score)));
                let doc = index.doc(position);
                hits.push(Hit {
                    id: doc.id.clone(),
                    score,
                    source: doc.source.clone(),
                    seq_no: Some(doc.seq_no),
                    version: None,
                    sort: sort_values(doc, score, sort_fields),
                    explain: None,
                    highlight: None,
                    matched_queries: Vec::new(),
                    passage: None,
                });
            }
            // Per-segment top-K only: the merge never needs more than one page.
            hits.sort_by(|left, right| {
                right
                    .score
                    .partial_cmp(&left.score)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| left.id.cmp(&right.id))
            });
            hits.truncate(page);
            runs.push(hits);
        }

        Ok(SearchResult {
            hits: merge_hits(runs, from, size, sort_fields),
            total: TotalHits {
                value: total,
                relation: TotalHitsRelation::Eq,
            },
            took_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            aggs: None,
            timed_out: false,
            profile: None,
            max_score,
            script_failure: None,
            savings: None,
        })
    }
}

/// One-shot convenience: plan-free execution of an already-built plan.
///
/// # Errors
///
/// As [`ShardSearcher::search`].
pub fn search_snapshot(
    snapshot: Arc<ShardSnapshot>,
    plan: &ExecutionPlan,
    from: usize,
    size: usize,
) -> Result<SearchResult> {
    ShardSearcher::new(snapshot).search(plan, from, size, &[])
}

// ─────────────────────────────────────────────────────────────────────────────
// Per-segment execution
// ─────────────────────────────────────────────────────────────────────────────

/// One segment's live documents plus the analysis its scoring needs.
///
/// Tokenisation happens once per (field, document) at construction, so a plan
/// with many terms over the same field does not re-analyse text per clause.
struct SegmentIndex {
    docs: Vec<StoredDoc>,
    /// `field -> per-document analysed tokens`.
    tokens: HashMap<String, Vec<Vec<String>>>,
    /// `field -> token -> document frequency`, within this segment only.
    doc_freq: HashMap<String, HashMap<String, u64>>,
    /// `field -> mean field length in tokens`, floored at 1 for BM25.
    avg_len: HashMap<String, f32>,
}

impl SegmentIndex {
    fn new(docs: Vec<StoredDoc>, fields: &HashSet<String>) -> Self {
        let total = docs.len() as u64;
        let mut tokens: HashMap<String, Vec<Vec<String>>> = HashMap::new();
        let mut doc_freq: HashMap<String, HashMap<String, u64>> = HashMap::new();
        let mut avg_len = HashMap::new();

        for field in fields {
            let per_doc: Vec<Vec<String>> = docs
                .iter()
                .map(|doc| {
                    let mut analysed = Vec::new();
                    for text in field_strings(&doc.source, field) {
                        analysed.extend(tokenize(&text));
                    }
                    analysed
                })
                .collect();

            let mut frequencies: HashMap<String, u64> = HashMap::new();
            let mut total_len = 0_usize;
            for analysed in &per_doc {
                total_len += analysed.len();
                for token in analysed.iter().collect::<HashSet<_>>() {
                    *frequencies.entry(token.clone()).or_insert(0) += 1;
                }
            }

            let mean = if total == 0 {
                1.0
            } else {
                (total_len as f32 / total as f32).max(1.0)
            };
            avg_len.insert(field.clone(), mean);
            doc_freq.insert(field.clone(), frequencies);
            tokens.insert(field.clone(), per_doc);
        }

        Self {
            docs,
            tokens,
            doc_freq,
            avg_len,
        }
    }

    fn doc(&self, position: usize) -> &StoredDoc {
        &self.docs[position]
    }

    fn field_tokens(&self, field: &str, position: usize) -> &[String] {
        self.tokens
            .get(field)
            .and_then(|rows| rows.get(position))
            .map_or(&[], Vec::as_slice)
    }

    fn scorer(&self, field: &str) -> Bm25Scorer {
        Bm25Scorer::new(
            self.avg_len.get(field).copied().unwrap_or(1.0),
            self.docs.len() as u64,
        )
    }

    fn document_frequency(&self, field: &str, token: &str) -> u64 {
        self.doc_freq
            .get(field)
            .and_then(|frequencies| frequencies.get(token))
            .copied()
            .unwrap_or(0)
    }

    /// Run a plan, returning one score slot per document (`None` = no match).
    fn run(&self, plan: &ExecutionPlan) -> Result<Vec<Option<f32>>> {
        let count = self.docs.len();
        let mut scores = vec![None; count];
        match plan {
            ExecutionPlan::MatchAll => scores.fill(Some(1.0)),
            ExecutionPlan::MatchNone => {}
            ExecutionPlan::FtsSearch {
                field,
                tokens,
                require_all,
                phrase,
                slop,
                ..
            } => {
                let scorer = self.scorer(field);
                // The planner splits on whitespace; the document side is
                // analysed, so the query side must be too or `chunk_id_2`
                // would never meet its own sub-tokens.
                let query_tokens = analyse_query(tokens);
                for (position, slot) in scores.iter_mut().enumerate() {
                    let doc_tokens = self.field_tokens(field, position);
                    if doc_tokens.is_empty() {
                        continue;
                    }
                    let hits = query_tokens
                        .iter()
                        .filter(|token| doc_tokens.contains(token))
                        .count();
                    let matched = if *require_all {
                        hits == query_tokens.len() && !query_tokens.is_empty()
                    } else {
                        hits > 0
                    };
                    if !matched {
                        continue;
                    }
                    if *phrase && !phrase_matches(doc_tokens, &query_tokens, *slop) {
                        continue;
                    }
                    let mut score = 0.0_f32;
                    for token in &query_tokens {
                        let term_freq = doc_tokens.iter().filter(|seen| *seen == token).count();
                        if term_freq == 0 {
                            continue;
                        }
                        score += scorer.score_term(
                            self.document_frequency(field, token),
                            term_freq as u32,
                            doc_tokens.len() as u32,
                        );
                    }
                    *slot = Some(score);
                }
            }
            ExecutionPlan::FtsScan { field, terms, .. } => {
                let scorer = self.scorer(field);
                let wanted: Vec<String> = terms.iter().map(term_text).collect();
                for position in 0..count {
                    let doc_tokens = self.field_tokens(field, position);
                    let values = field_strings(&self.docs[position].source, field);
                    let mut score = 0.0_f32;
                    let mut matched = false;
                    for term in &wanted {
                        // A term query names one indexed term. A spelling that
                        // analyses to a single token is that token (`rust`);
                        // anything longer (`src/gc.rs`) can only mean the whole
                        // stored value, so it must not be split into words that
                        // match by accident.
                        let analysed = analyse_query(std::slice::from_ref(term));
                        if analysed.len() == 1 {
                            let token = &analysed[0];
                            if doc_tokens.contains(token) {
                                matched = true;
                                let term_freq = doc_tokens
                                    .iter()
                                    .filter(|seen| *seen == token)
                                    .count()
                                    .max(1);
                                score += scorer.score_term(
                                    self.document_frequency(field, token),
                                    term_freq as u32,
                                    doc_tokens.len().max(1) as u32,
                                );
                            }
                        }
                        if values.iter().any(|value| value == term) {
                            matched = true;
                            score += 1.0;
                        }
                    }
                    if matched {
                        scores[position] = Some(score);
                    }
                }
            }
            ExecutionPlan::RangeScan {
                field,
                gte,
                gt,
                lte,
                lt,
                ..
            } => {
                for position in 0..count {
                    let matched = field_strings(&self.docs[position].source, field)
                        .iter()
                        .any(|value| in_range(value, gte, gt, lte, lt));
                    if matched {
                        scores[position] = Some(1.0);
                    }
                }
            }
            ExecutionPlan::PrefixScan {
                field,
                prefix,
                wildcard,
                ..
            } => {
                let needle = prefix.to_lowercase();
                for position in 0..count {
                    let mut matched = field_strings(&self.docs[position].source, field)
                        .iter()
                        .any(|value| {
                            let value = value.to_lowercase();
                            if *wildcard {
                                wildcard_match(&needle, &value)
                            } else {
                                value.starts_with(&needle)
                            }
                        });
                    if !matched {
                        matched = self.field_tokens(field, position).iter().any(|token| {
                            if *wildcard {
                                wildcard_match(&needle, token)
                            } else {
                                token.starts_with(&needle)
                            }
                        });
                    }
                    if matched {
                        scores[position] = Some(1.0);
                    }
                }
            }
            ExecutionPlan::ExistsScan { field } => {
                for (position, doc) in self.docs.iter().enumerate() {
                    if field_present(&doc.source, field) {
                        scores[position] = Some(1.0);
                    }
                }
            }
            ExecutionPlan::IdLookup { ids } => {
                let wanted: HashSet<&str> = ids.iter().map(String::as_str).collect();
                for (position, doc) in self.docs.iter().enumerate() {
                    if wanted.contains(doc.id.as_str()) {
                        scores[position] = Some(1.0);
                    }
                }
            }
            ExecutionPlan::BoolCombine {
                must,
                should,
                must_not,
                filter,
                minimum_should_match,
                ..
            } => {
                let must_runs = self.run_all(must)?;
                let filter_runs = self.run_all(filter)?;
                let must_not_runs = self.run_all(must_not)?;
                let should_runs = self.run_all(should)?;
                let required = required_should(
                    minimum_should_match.as_ref(),
                    should.len(),
                    !must.is_empty() || !filter.is_empty(),
                );
                for position in 0..count {
                    if must_runs.iter().any(|run| run[position].is_none())
                        || filter_runs.iter().any(|run| run[position].is_none())
                        || must_not_runs.iter().any(|run| run[position].is_some())
                    {
                        continue;
                    }
                    let should_matched = should_runs
                        .iter()
                        .filter(|run| run[position].is_some())
                        .count();
                    if should_matched < required {
                        continue;
                    }
                    let score: f32 = must_runs
                        .iter()
                        .filter_map(|run| run[position])
                        .sum::<f32>()
                        + should_runs
                            .iter()
                            .filter_map(|run| run[position])
                            .sum::<f32>();
                    scores[position] = Some(score);
                }
            }
            ExecutionPlan::ConstantScore { score, inner, .. } => {
                for (position, matched) in self.run(inner)?.into_iter().enumerate() {
                    if matched.is_some() {
                        scores[position] = Some(*score);
                    }
                }
            }
            ExecutionPlan::Boost { boost, inner, .. } => {
                for (position, matched) in self.run(inner)?.into_iter().enumerate() {
                    if let Some(score) = matched {
                        scores[position] = Some(score * boost);
                    }
                }
            }
            ExecutionPlan::HybridMerge { plans, fusion, .. } => {
                let mut ranks: Vec<HashMap<usize, usize>> = Vec::with_capacity(plans.len());
                let mut raw: Vec<Vec<Option<f32>>> = Vec::with_capacity(plans.len());
                for (sub_plan, _) in plans {
                    let run = self.run(sub_plan)?;
                    let mut ordered: Vec<(usize, f32)> = run
                        .iter()
                        .enumerate()
                        .filter_map(|(position, score)| score.map(|score| (position, score)))
                        .collect();
                    ordered.sort_by(|left, right| {
                        right
                            .1
                            .partial_cmp(&left.1)
                            .unwrap_or(Ordering::Equal)
                            .then_with(|| left.0.cmp(&right.0))
                    });
                    ranks.push(
                        ordered
                            .iter()
                            .enumerate()
                            .map(|(rank, (position, _))| (*position, rank + 1))
                            .collect(),
                    );
                    raw.push(run);
                }
                let fused = match fusion {
                    FusionStrategy::Rrf { k } => {
                        let k = f32::from(u16::try_from(*k).unwrap_or(u16::MAX));
                        let mut fused = vec![0.0_f32; count];
                        let mut seen = vec![false; count];
                        for (index, (_, weight)) in plans.iter().enumerate() {
                            for (position, rank) in &ranks[index] {
                                fused[*position] += weight / (k + *rank as f32);
                                seen[*position] = true;
                            }
                        }
                        seen.iter()
                            .enumerate()
                            .map(|(position, matched)| matched.then(|| fused[position]))
                            .collect()
                    }
                    FusionStrategy::Linear | FusionStrategy::Learned => {
                        // Min-max normalise each run, then add weight * normalised.
                        let mut fused = vec![0.0_f32; count];
                        let mut seen = vec![false; count];
                        for (index, (_, weight)) in plans.iter().enumerate() {
                            let values: Vec<f32> = raw[index].iter().flatten().copied().collect();
                            let low = values.iter().copied().fold(f32::INFINITY, f32::min);
                            let high = values.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                            let span = (high - low).max(f32::EPSILON);
                            for (position, score) in raw[index].iter().enumerate() {
                                let Some(score) = score else { continue };
                                let normalised = (score - low) / span;
                                fused[position] += weight * normalised;
                                seen[position] = true;
                            }
                        }
                        seen.iter()
                            .enumerate()
                            .map(|(position, matched)| matched.then(|| fused[position]))
                            .collect()
                    }
                };
                scores = fused;
            }
            ExecutionPlan::VectorScan { .. } | ExecutionPlan::SemanticScan { .. } => {
                unreachable!("rejected by reject_unsupported")
            }
        }
        Ok(scores)
    }

    fn run_all(&self, plans: &[ExecutionPlan]) -> Result<Vec<Vec<Option<f32>>>> {
        plans.iter().map(|plan| self.run(plan)).collect()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Plan helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Reject plans that need an index this storage engine does not have.
fn reject_unsupported(plan: &ExecutionPlan) -> Result<()> {
    match plan {
        ExecutionPlan::VectorScan { field, .. } => Err(QueryError::UnsupportedPlan(format!(
            "dense-vector k-NN on `{field}`: shard segments store text only"
        ))),
        ExecutionPlan::SemanticScan { field, .. } => Err(QueryError::UnsupportedPlan(format!(
            "semantic search on `{field}`: shard segments store no embeddings"
        ))),
        ExecutionPlan::BoolCombine {
            must,
            should,
            must_not,
            filter,
            ..
        } => {
            for sub in must.iter().chain(should).chain(must_not).chain(filter) {
                reject_unsupported(sub)?;
            }
            Ok(())
        }
        ExecutionPlan::ConstantScore { inner, .. } | ExecutionPlan::Boost { inner, .. } => {
            reject_unsupported(inner)
        }
        ExecutionPlan::HybridMerge { plans, .. } => {
            for (sub, _) in plans {
                reject_unsupported(sub)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Field names a plan will analyse, so tokenisation is done once per field.
fn plan_fields(plan: &ExecutionPlan) -> HashSet<String> {
    let mut fields = HashSet::new();
    collect_fields(plan, &mut fields);
    fields
}

fn collect_fields(plan: &ExecutionPlan, out: &mut HashSet<String>) {
    match plan {
        ExecutionPlan::FtsScan { field, .. }
        | ExecutionPlan::FtsSearch { field, .. }
        | ExecutionPlan::RangeScan { field, .. }
        | ExecutionPlan::PrefixScan { field, .. }
        | ExecutionPlan::ExistsScan { field }
        | ExecutionPlan::VectorScan { field, .. }
        | ExecutionPlan::SemanticScan { field, .. } => {
            out.insert(field.clone());
        }
        ExecutionPlan::BoolCombine {
            must,
            should,
            must_not,
            filter,
            ..
        } => {
            for sub in must.iter().chain(should).chain(must_not).chain(filter) {
                collect_fields(sub, out);
            }
        }
        ExecutionPlan::ConstantScore { inner, .. } | ExecutionPlan::Boost { inner, .. } => {
            collect_fields(inner, out);
        }
        ExecutionPlan::HybridMerge { plans, .. } => {
            for (sub, _) in plans {
                collect_fields(sub, out);
            }
        }
        ExecutionPlan::MatchAll | ExecutionPlan::MatchNone | ExecutionPlan::IdLookup { .. } => {}
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Source access
// ─────────────────────────────────────────────────────────────────────────────

/// Every scalar value stored at `field` (a dotted path), rendered as text.
///
/// Arrays are flattened; objects contribute nothing (they are not terms).
fn field_strings(source: &Value, field: &str) -> Vec<String> {
    let mut values = Vec::new();
    walk_path(source, &field.split('.').collect::<Vec<_>>(), &mut values);
    values
}

fn walk_path(node: &Value, path: &[&str], out: &mut Vec<String>) {
    let Some((head, rest)) = path.split_first() else {
        push_scalar(node, out);
        return;
    };
    match node {
        Value::Object(map) => {
            if let Some(child) = map.get(*head) {
                walk_path(child, rest, out);
            }
        }
        // An array of objects at this level means "any element", not a key.
        Value::Array(items) => {
            for item in items {
                walk_path(item, path, out);
            }
        }
        _ => {}
    }
}

fn push_scalar(node: &Value, out: &mut Vec<String>) {
    match node {
        Value::String(text) => out.push(text.clone()),
        Value::Number(number) => out.push(number.to_string()),
        Value::Bool(flag) => out.push(flag.to_string()),
        Value::Array(items) => {
            for item in items {
                push_scalar(item, out);
            }
        }
        _ => {}
    }
}

/// `true` when `field` exists and holds something other than `null`.
fn field_present(source: &Value, field: &str) -> bool {
    fn walk(node: &Value, path: &[&str]) -> bool {
        let Some((head, rest)) = path.split_first() else {
            return !node.is_null();
        };
        match node {
            Value::Object(map) => map.get(*head).is_some_and(|child| walk(child, rest)),
            Value::Array(items) => items.iter().any(|item| walk(item, path)),
            _ => false,
        }
    }
    walk(source, &field.split('.').collect::<Vec<_>>())
}

fn term_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Analyse planner-side query tokens the way documents were analysed, falling
/// back to a lowercased spelling when analysis yields nothing (punctuation-only
/// term, single character).
fn analyse_query(tokens: &[String]) -> Vec<String> {
    let analysed: Vec<String> = tokens.iter().flat_map(|token| tokenize(token)).collect();
    if analysed.is_empty() {
        return tokens
            .iter()
            .map(|token| token.trim().to_lowercase())
            .filter(|token| !token.is_empty())
            .collect();
    }
    analysed
}

fn in_range(
    value: &str,
    gte: &Option<Value>,
    gt: &Option<Value>,
    lte: &Option<Value>,
    lt: &Option<Value>,
) -> bool {
    let numeric = value.parse::<f64>().ok();
    let within = |bound: &Option<Value>, inclusive: bool| -> bool {
        let Some(bound) = bound else { return true };
        // Numbers compare numerically; anything else falls back to string order
        // so a keyword range still means what it says.
        match (
            numeric,
            bound
                .as_f64()
                .or_else(|| bound.as_str().and_then(|t| t.parse().ok())),
        ) {
            (Some(left), Some(right)) => {
                if inclusive {
                    left >= right
                } else {
                    left > right
                }
            }
            _ => {
                let right = term_text(bound);
                let ordering = value.cmp(right.as_str());
                if inclusive {
                    ordering != Ordering::Less
                } else {
                    ordering == Ordering::Greater
                }
            }
        }
    };
    within(gte, true) && within(gt, false) && within(lte, true) && within(lt, false)
}

/// Lucene-style `*` / `?` matching over a lowercase needle.
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    // Iterative backtracking matcher: remembers the last `*` it could revisit.
    let (mut p, mut t) = (0_usize, 0_usize);
    let mut star: Option<usize> = None;
    let mut resume = 0_usize;
    while t < text.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some(p);
                resume = t;
                p += 1;
            }
            Some('?') => {
                p += 1;
                t += 1;
            }
            Some(literal) if *literal == text[t] => {
                p += 1;
                t += 1;
            }
            _ => match star {
                Some(position) => {
                    p = position + 1;
                    resume += 1;
                    t = resume;
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|character| *character == '*')
}

/// Phrase matching under ordered-gap semantics: tokens must appear in order
/// with at most `slop` extra tokens between them in total.
fn phrase_matches(doc_tokens: &[String], query_tokens: &[String], slop: u32) -> bool {
    let Some((first, rest)) = query_tokens.split_first() else {
        return false;
    };
    if rest.is_empty() {
        return doc_tokens.contains(first);
    }
    for (start, token) in doc_tokens.iter().enumerate() {
        if token != first {
            continue;
        }
        let (mut cursor, mut gaps, mut ok) = (start, 0_usize, true);
        for wanted in rest {
            match doc_tokens
                .iter()
                .enumerate()
                .skip(cursor + 1)
                .find(|(_, seen)| *seen == wanted)
            {
                Some((found, _)) => {
                    gaps += found - cursor - 1;
                    cursor = found;
                }
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok && gaps <= slop as usize {
            return true;
        }
    }
    false
}

/// Values echoed back in each hit's `sort` array, so `search_after` has a key.
fn sort_values(doc: &StoredDoc, score: f32, sort_fields: &[SortField]) -> Vec<Value> {
    sort_fields
        .iter()
        .map(|sort_field| match sort_field.field.as_str() {
            "_score" => number_or_zero(score),
            "_doc" => Value::String(doc.id.clone()),
            field => field_strings(&doc.source, field)
                .into_iter()
                .next()
                .map(Value::String)
                .unwrap_or(Value::Null),
        })
        .collect()
}

fn number_or_zero(value: f32) -> Value {
    serde_json::Number::from_f64(f64::from(value)).map_or(Value::Null, Value::Number)
}

/// `minimum_should_match` for a caller that has the parsed spec in hand.
///
/// Applies the same rule as a parsed query: an explicit spec wins; otherwise,
/// with no `must`/`filter` and at least one `should`, one `should` must match
/// (an empty `bool` therefore matches every document, as ES does).
#[must_use]
pub fn required_should(spec: Option<&MinShouldMatch>, should_count: usize, must: bool) -> usize {
    spec.and_then(|spec| spec.required(should_count))
        .unwrap_or(usize::from(!must && should_count > 0))
}
