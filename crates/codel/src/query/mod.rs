//! Query DSL for the code index, cloned from `xerj-query`.
//!
//! Same architecture as upstream: a JSON body is parsed into one [`ast::QueryNode`]
//! tree, rewritten into a canonical form, planned into an [`planner::ExecutionPlan`],
//! executed per segment, and merged into a global top-K. The enum-collapses-the-DSL
//! design is upstream's and is the reason this port can stay a handful of
//! recursive functions instead of a visitor per query class.
//!
//! ## Architecture overview
//!
//! ```text
//! HTTP body (JSON)
//!      │
//!      ▼
//!  parser::parse_request()   ← ES-compatible query DSL
//!      │
//!      ▼ SearchRequest { query: QueryNode, … }
//!      │
//!  rewriter::rewrite()        ← up to 16 optimisation passes
//!      │
//!      ▼ QueryNode (canonical form)
//!      │
//!  planner::plan_query()     ← QueryNode → ExecutionPlan
//!      │
//!      ▼ ExecutionPlan
//!      │
//!  SegmentExecutor::execute() (per segment, in parallel)
//!      │
//!      ▼ Vec<Hit>  (per segment)
//!      │
//!  executor::merge_hits()    ← global top-K
//!      │
//!      ▼ SearchResult { hits, total, took_ms, aggs }
//! ```
//!
//! ## Why one enum?
//!
//! Elasticsearch's query layer has ~60 Java `Query` classes, each with its own
//! visitor, rewriter, and weight.  xerj collapses this into a single
//! [`QueryNode`] enum.  Rewriters and planners are plain recursive functions —
//! no visitor boilerplate, no dynamic dispatch, no allocation per node type.
//!
//! ## Supported query types
//!
//! All standard Elasticsearch query types are supported:
//!
//! | Category | Types |
//! |---|---|
//! | Full-text | `match`, `match_phrase`, `multi_match`, `query_string` |
//! | Term-level | `term`, `terms`, `range`, `prefix`, `wildcard`, `exists`, `ids` |
//! | Compound | `bool`, `constant_score`, `boosting` |
//! | Special | `match_all`, `match_none` |
//! | AI-native | `knn`, `semantic`, `hybrid` |

pub mod ast;
pub mod dates;
pub mod error;
pub mod executor;
pub mod parser;
pub mod planner;
pub mod rewriter;
pub mod schema;
pub mod shards;
pub mod sort;

// ─────────────────────────────────────────────────────────────────────────────
// Public re-exports (the "prelude" for crates that depend on xerj-query)
// ─────────────────────────────────────────────────────────────────────────────

// AST types
pub use ast::{
    BoolOperator, FusionStrategy, MinShouldMatch, MultiMatchType, QueryNode, SavingsMode,
    SearchRequest, SourceFilter, WeightedQuery,
};

// Error types
pub use error::{ParseError, QueryError, Result};

// Parser
pub use parser::{parse_query, parse_request, track_total_hits_refusal};

// Rewriter
pub use rewriter::{apply_default_match_operator, rewrite};

// Planner
pub use planner::{ExecutionPlan, plan_query};

// Executor
pub use executor::{
    Explanation, Hit, SearchResult, SegmentExecutor, TopKHeap, TotalHits, TotalHitsRelation,
    merge_hits, merge_totals,
};

// Sort
pub use shards::{ShardSearcher, search_snapshot};
pub use sort::{SortField, SortMissing, SortMode, SortOrder, compare_sort_keys};

// ─────────────────────────────────────────────────────────────────────────────
// High-level convenience API
// ─────────────────────────────────────────────────────────────────────────────

use crate::query::schema::Schema;

/// Parse, rewrite, and plan a query in one call.
///
/// This is the standard entry point used by the REST layer.
///
/// ```rust,ignore
/// let (request, plan) = codel::query::prepare_query(&body, &schema)?;
/// ```
pub fn prepare_query(
    body: &serde_json::Value,
    schema: &Schema,
) -> Result<(SearchRequest, ExecutionPlan)> {
    let req = parse_request(body)?;
    let optimised = rewrite(req.query.clone());
    let plan = plan_query(optimised, schema)?;
    Ok((req, plan))
}
