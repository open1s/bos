//! Query answers memoized by the generation they were computed against.
//!
//! A search is answered by walking the graph's posting lists, scoring the
//! matches and reading a snippet out of every hit's file, and an agent asks the
//! same handful of searches over and over - once to find a symbol, again after
//! reading a file. The answer is therefore remembered under the workspace
//! identity, the manifest digest of the graph it came from, the query text and
//! the two limits that shaped it. A single edited byte moves the digest, so a
//! cached answer can only ever describe the tree it was computed from; nothing
//! has to invalidate it.
//!
//! The cache is interior-mutable and bounded: a host holds one beside its graph
//! cache and asks it with `&Answers` from a borrow that is still holding the
//! graph.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::Value;

/// Answers kept before the least recently used one is dropped.
const ANSWER_LIMIT: usize = 256;

/// Everything that makes one answer the answer to this question.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct AnswerKey {
    /// Host-owned workspace identity.
    pub workspace: String,
    /// Manifest digest of the graph the answer was computed from.
    pub digest: String,
    /// Query text as the caller sent it.
    pub query: String,
    /// Maximum number of hits.
    pub limit: usize,
    /// Answer token budget.
    pub tokens: usize,
}

impl AnswerKey {
    /// One search's identity.
    #[must_use]
    pub fn new(
        workspace: impl Into<String>,
        digest: impl Into<String>,
        query: impl Into<String>,
        limit: usize,
        tokens: usize,
    ) -> Self {
        Self {
            workspace: workspace.into(),
            digest: digest.into(),
            query: query.into(),
            limit,
            tokens,
        }
    }
}

/// Counters a host can report or a test can assert on.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AnswerStats {
    /// Answers served from the cache.
    pub hits: u64,
    /// Answers computed and stored.
    pub misses: u64,
}

struct Entry {
    value: Value,
    used: u64,
}

struct Inner {
    entries: HashMap<AnswerKey, Entry>,
    limit: usize,
    tick: u64,
    stats: AnswerStats,
}

/// Query answers, memoized by generation and question.
///
/// Cloning shares the cache: a host keeps one handle and hands a clone to a
/// call that already borrows its graph, so the borrow checker never forces a
/// second cache.
#[derive(Clone)]
pub struct Answers {
    inner: Arc<Mutex<Inner>>,
}

impl Default for Answers {
    fn default() -> Self {
        Self::new()
    }
}

impl Answers {
    /// A cache sized for one agent session's working set.
    #[must_use]
    pub fn new() -> Self {
        Self::with_limit(ANSWER_LIMIT)
    }

    /// A cache with an explicit entry limit.
    #[must_use]
    pub fn with_limit(limit: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                entries: HashMap::new(),
                limit,
                tick: 0,
                stats: AnswerStats::default(),
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // The entries are plain serialized answers, so a panic elsewhere in the
        // process does not make them unusable.
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// The answer stored for this question, when there is one.
    #[must_use]
    pub fn get(&self, key: &AnswerKey) -> Option<Value> {
        let mut inner = self.lock();
        let value = inner.entries.get(key).map(|entry| entry.value.clone())?;
        inner.tick = inner.tick.saturating_add(1);
        let tick = inner.tick;
        if let Some(entry) = inner.entries.get_mut(key) {
            entry.used = tick;
        }
        inner.stats.hits = inner.stats.hits.saturating_add(1);
        Some(value)
    }

    /// Remember one answer, dropping the least recently used one when full.
    pub fn put(&self, key: AnswerKey, value: Value) {
        let mut inner = self.lock();
        inner.stats.misses = inner.stats.misses.saturating_add(1);
        if inner.limit == 0 {
            return;
        }
        inner.tick = inner.tick.saturating_add(1);
        let tick = inner.tick;
        inner.entries.insert(key, Entry { value, used: tick });
        while inner.entries.len() > inner.limit {
            let Some(victim) = inner
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(key, _)| key.clone())
            else {
                return;
            };
            inner.entries.remove(&victim);
        }
    }

    /// Counters since this cache was created.
    #[must_use]
    pub fn stats(&self) -> AnswerStats {
        self.lock().stats
    }

    /// Number of answers currently held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key(query: &str, digest: &str) -> AnswerKey {
        AnswerKey::new("workspace", digest, query, 20, 4000)
    }

    #[test]
    fn a_repeated_question_is_answered_from_the_cache() {
        let answers = Answers::new();
        assert!(answers.get(&key("alpha", "d1")).is_none());
        answers.put(key("alpha", "d1"), json!({"hits": ["alpha"]}));
        assert_eq!(
            answers.get(&key("alpha", "d1")),
            Some(json!({"hits": ["alpha"]}))
        );
        assert_eq!(answers.stats().misses, 1);
        assert_eq!(answers.stats().hits, 1);
    }

    #[test]
    fn a_moved_generation_is_a_different_question() {
        let answers = Answers::new();
        answers.put(key("alpha", "d1"), json!({"hits": ["alpha"]}));
        assert!(
            answers.get(&key("alpha", "d2")).is_none(),
            "an answer never outlives the generation it described"
        );
        assert!(answers.get(&key("beta", "d1")).is_none());
        assert!(
            answers
                .get(&AnswerKey::new("other", "d1", "alpha", 20, 4000))
                .is_none()
        );
        assert!(
            answers
                .get(&AnswerKey::new("workspace", "d1", "alpha", 5, 4000))
                .is_none(),
            "a different limit is a different answer"
        );
    }

    #[test]
    fn the_cache_is_bounded_and_drops_the_least_recently_used_answer() {
        let answers = Answers::with_limit(2);
        answers.put(key("alpha", "d1"), json!(1));
        answers.put(key("beta", "d1"), json!(2));
        // Touching alpha makes beta the least recently used answer.
        assert_eq!(answers.get(&key("alpha", "d1")), Some(json!(1)));
        answers.put(key("gamma", "d1"), json!(3));
        assert_eq!(answers.len(), 2);
        assert!(answers.get(&key("beta", "d1")).is_none());
        assert!(answers.get(&key("alpha", "d1")).is_some());
        assert!(answers.get(&key("gamma", "d1")).is_some());
    }

    #[test]
    fn a_zero_limit_cache_computes_every_answer() {
        let answers = Answers::with_limit(0);
        answers.put(key("alpha", "d1"), json!(1));
        assert_eq!(answers.len(), 0);
        assert!(answers.get(&key("alpha", "d1")).is_none());
    }
}
