//! BM25 lexical index over unit tokens.
//!
//! The index is keyed by the stable [`UnitRef::key`](crate::model::UnitRef)
//! string, so a hit can be mapped back to the unit table without a second
//! identity scheme. Text is tokenized by
//! [`tokenize`], which runs xerj's `code` analyzer
//! (Unicode word boundaries, then the word-delimiter split on camel-case,
//! acronym and letter/digit boundaries). A query term with no exact posting
//! expands to the vocabulary terms that start with it, so a partial identifier
//! still retrieves.
//!
//! Scoring is Okapi BM25 over per-unit term frequencies, computed by the
//! [`Bm25Scorer`] codel clones from xerj, so the constants and the formula are
//! upstream's. Nothing here executes workspace code, calls an external
//! service, or stores the text it indexes beyond the postings it derives.

use std::collections::BTreeMap;

use crate::bm25::Bm25Scorer;
use crate::model::{tokenize, tokenize_runs};

/// Default BM25 term-frequency saturation, from the cloned
/// [`crate::bm25`] scorer so this index cannot drift from xerj's constants.
pub const DEFAULT_BM25_K1: f32 = crate::bm25::DEFAULT_K1;

/// Default BM25 length-normalization, from the cloned [`crate::bm25`] scorer.
pub const DEFAULT_BM25_B: f32 = crate::bm25::DEFAULT_B;

/// Largest number of vocabulary terms one query term may expand to when it has
/// no exact posting, matching the bounded prefix expansion a search engine
/// applies so a short prefix cannot fan out over a whole vocabulary.
pub const MAX_PREFIX_EXPANSIONS: usize = 16;

/// Shortest query term, in bytes, that expands by prefix when it has no exact
/// posting. Below this a guess is cheaper than the expansion.
pub const MIN_PREFIX_LEN: usize = 3;

/// One ranked lexical hit.
#[derive(Clone, Debug, PartialEq)]
pub struct LexicalHit {
    /// Unit key that matched.
    pub key: String,
    /// BM25 score.
    pub score: f32,
    /// Distinct query terms that occurred in the unit, in query order.
    pub matched_terms: Vec<String>,
}

/// Inverted index with per-unit term frequencies and lengths.
#[derive(Clone, Debug)]
pub struct LexicalIndex {
    postings: BTreeMap<String, BTreeMap<String, u32>>,
    lengths: BTreeMap<String, u32>,
    /// Terms written by each unit, so dropping or replacing a unit touches
    /// only its own postings instead of walking the whole vocabulary.
    unit_terms: BTreeMap<String, Vec<String>>,
    total_length: u64,
    k1: f32,
    b: f32,
}

impl Default for LexicalIndex {
    fn default() -> Self {
        Self::new(DEFAULT_BM25_K1, DEFAULT_BM25_B)
    }
}

impl LexicalIndex {
    /// Empty index with explicit BM25 parameters.
    #[must_use]
    pub fn new(k1: f32, b: f32) -> Self {
        Self {
            postings: BTreeMap::new(),
            lengths: BTreeMap::new(),
            unit_terms: BTreeMap::new(),
            total_length: 0,
            k1,
            b,
        }
    }

    /// Number of indexed units.
    #[must_use]
    pub fn unit_count(&self) -> usize {
        self.lengths.len()
    }

    /// Number of distinct terms.
    #[must_use]
    pub fn term_count(&self) -> usize {
        self.postings.len()
    }

    /// Average indexed unit length in tokens.
    #[must_use]
    pub fn average_length(&self) -> f32 {
        if self.lengths.is_empty() {
            0.0
        } else {
            self.total_length as f32 / self.lengths.len() as f32
        }
    }

    /// Whether `key` is indexed.
    #[must_use]
    pub fn contains(&self, key: &str) -> bool {
        self.lengths.contains_key(key)
    }

    /// Terms of one indexed unit, with their frequencies.
    #[must_use]
    pub fn terms(&self, key: &str) -> Vec<(&str, u32)> {
        let Some(terms) = self.unit_terms.get(key) else {
            return Vec::new();
        };
        terms
            .iter()
            .filter_map(|term| {
                self.postings
                    .get(term)
                    .and_then(|docs| docs.get(key))
                    .map(|tf| (term.as_str(), *tf))
            })
            .collect()
    }

    /// Replace the indexed text of `key`.
    ///
    /// Re-indexing the same key removes its previous postings first, so an
    /// incremental update never leaves stale terms behind.
    pub fn upsert(&mut self, key: &str, text: &str) {
        self.remove(key);
        let tokens = tokenize(text);
        if tokens.is_empty() {
            return;
        }
        let mut frequencies: BTreeMap<String, u32> = BTreeMap::new();
        for token in tokens {
            *frequencies.entry(token).or_insert(0) += 1;
        }
        let length: u32 = frequencies.values().sum();
        let mut written = Vec::with_capacity(frequencies.len());
        for (term, tf) in frequencies {
            self.postings
                .entry(term.clone())
                .or_default()
                .insert(key.to_owned(), tf);
            written.push(term);
        }
        self.lengths.insert(key.to_owned(), length);
        self.unit_terms.insert(key.to_owned(), written);
        self.total_length = self.total_length.saturating_add(u64::from(length));
    }

    /// Drop `key` and all of its postings.
    ///
    /// Only the terms this unit wrote are visited, so removal stays
    /// proportional to the unit's own text rather than to the vocabulary.
    pub fn remove(&mut self, key: &str) {
        let Some(length) = self.lengths.remove(key) else {
            return;
        };
        self.total_length = self.total_length.saturating_sub(u64::from(length));
        let Some(terms) = self.unit_terms.remove(key) else {
            return;
        };
        for term in terms {
            let Some(docs) = self.postings.get_mut(&term) else {
                continue;
            };
            docs.remove(key);
            if docs.is_empty() {
                self.postings.remove(&term);
            }
        }
    }

    /// Inverse document frequency of one term.
    ///
    /// Scored by the cloned [`Bm25Scorer`], so the formula is xerj's
    /// (Elasticsearch's `BM25Similarity`), not a local restatement of it.
    #[must_use]
    pub fn idf(&self, term: &str) -> f32 {
        if self.lengths.is_empty() {
            return 0.0;
        }
        let scorer = self.scorer();
        let matching = self.postings.get(term).map_or(0, BTreeMap::len) as u64;
        scorer.idf(matching)
    }

    /// The scorer these postings are ranked with.
    #[must_use]
    fn scorer(&self) -> Bm25Scorer {
        Bm25Scorer::with_params(
            self.k1,
            self.b,
            self.average_length(),
            self.lengths.len() as u64,
        )
    }

    /// Indexed terms a query term matches.
    ///
    /// An exact hit wins, so a query never changes meaning because a longer
    /// neighbour exists. A term with no exact hit expands to the terms that
    /// start with it — the FST prefix scan a search engine does — because
    /// callers ask for half-remembered identifiers (`retriev`, `chunk_id`)
    /// rather than dictionary words. Expansion is lexicographically bounded by
    /// [`MAX_PREFIX_EXPANSIONS`] and needs [`MIN_PREFIX_LEN`] bytes, so a query
    /// over a large vocabulary stays cheap and predictable.
    fn match_terms(&self, term: &str) -> Vec<&str> {
        if let Some((exact, _)) = self.postings.get_key_value(term) {
            return vec![exact.as_str()];
        }
        // Only word-shaped terms expand: numeric fragments (`25` out of `bm25`)
        // fan out over unrelated literals and add noise rather than recall.
        if term.len() < MIN_PREFIX_LEN || !term.starts_with(|ch: char| ch.is_alphabetic()) {
            return Vec::new();
        }
        self.postings
            .range(term.to_owned()..)
            .take_while(|(candidate, _)| candidate.starts_with(term))
            .take(MAX_PREFIX_EXPANSIONS)
            .map(|(candidate, _)| candidate.as_str())
            .collect()
    }

    /// Rank every unit matching the query.
    ///
    /// A query *word* scores the best contribution among the indexed terms it
    /// matches (`Self::match_terms`), so prefix expansion never multiplies a
    /// word's weight. The sub-words of one word are alternatives for that word
    /// and all of them must occur — `bm25` is `bm` and `25`, not any unit that
    /// happens to contain `25` — while distinct words are combined as
    /// alternatives, which is what makes a multi-word query retrieval rather
    /// than an AND filter. Ties are broken by unit key, so the ranking is
    /// deterministic for a given index generation.
    #[must_use]
    pub fn search(&self, text: &str) -> Vec<LexicalHit> {
        let words = tokenize_runs(text);
        if words.is_empty() || self.lengths.is_empty() {
            return Vec::new();
        }

        let scorer = Bm25Scorer::with_params(
            self.k1,
            self.b,
            self.average_length().max(f32::EPSILON),
            self.lengths.len() as u64,
        );
        let mut scores: BTreeMap<&str, (f32, Vec<String>)> = BTreeMap::new();
        let mut seen_words: BTreeMap<&[String], ()> = BTreeMap::new();

        for word in &words {
            let signature = word.as_slice();
            if seen_words.insert(signature, ()).is_some() {
                continue;
            }
            let mut parts: Vec<BTreeMap<&str, f32>> = Vec::with_capacity(word.len());
            for term in word {
                let mut matches: BTreeMap<&str, f32> = BTreeMap::new();
                for candidate in self.match_terms(term) {
                    let Some(docs) = self.postings.get(candidate) else {
                        continue;
                    };
                    let document_frequency = docs.len() as u64;
                    for (key, tf) in docs {
                        let length = self.lengths.get(key).copied().unwrap_or(0);
                        let contribution = scorer.score_term(document_frequency, *tf, length);
                        matches
                            .entry(key.as_str())
                            .and_modify(|score| *score = score.max(contribution))
                            .or_insert(contribution);
                    }
                }
                if matches.is_empty() {
                    parts.clear();
                    break;
                }
                parts.push(matches);
            }

            let Some((first, rest)) = parts.split_first() else {
                continue;
            };
            for (key, contribution) in first {
                let mut total = *contribution;
                let mut complete = true;
                for other in rest {
                    match other.get(key) {
                        Some(value) => total += value,
                        None => {
                            complete = false;
                            break;
                        }
                    }
                }
                if !complete {
                    continue;
                }
                let entry = scores.entry(key).or_insert((0.0, Vec::new()));
                entry.0 += total;
                entry.1.extend(word.iter().cloned());
            }
        }

        let mut hits: Vec<LexicalHit> = scores
            .into_iter()
            .map(|(key, (score, matched_terms))| LexicalHit {
                key: key.to_owned(),
                score,
                matched_terms,
            })
            .collect();
        hits.sort_by(|left, right| {
            right
                .score
                .total_cmp(&left.score)
                .then_with(|| left.key.cmp(&right.key))
        });
        hits
    }

    /// Units sharing the most terms with `text`, used as a related-units
    /// signal when a query has too few direct hits.
    #[must_use]
    pub fn related(&self, text: &str, exclude: &str, limit: usize) -> Vec<LexicalHit> {
        let mut hits: Vec<LexicalHit> = self
            .search(text)
            .into_iter()
            .filter(|hit| hit.key != exclude)
            .collect();
        hits.truncate(limit);
        hits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index() -> LexicalIndex {
        let mut index = LexicalIndex::default();
        index.upsert("a", "fn build_index() { hybrid_retriever }");
        index.upsert("b", "fn hybrid_search() { hybrid retriever }");
        index.upsert("c", "fn unrelated() { parse modules }");
        index
    }

    #[test]
    fn ranks_units_that_mention_more_query_terms_first() {
        let hits = index().search("hybrid retriever");
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|hit| hit.key != "c"));
        // `b` mentions `hybrid` twice and `retriever` once; `a` mentions
        // `hybrid` and `retriever` once each, and `b` is shorter per token
        // because `a` repeats `build`/`index`.
        assert_eq!(hits[0].key, "b");
        assert_eq!(hits[0].matched_terms, vec!["hybrid", "retriever"]);
    }

    #[test]
    fn reindexing_replaces_previous_postings() {
        let mut index = index();
        index.upsert("a", "fn completely_different_symbol()");
        assert!(index.search("build_index").iter().all(|hit| hit.key != "a"));
        assert!(
            index
                .search("completely different symbol")
                .iter()
                .any(|hit| hit.key == "a")
        );
        assert_eq!(index.unit_count(), 3);
    }

    #[test]
    fn removal_drops_empty_postings_and_keeps_lengths_consistent() {
        let mut index = index();
        index.remove("c");
        assert_eq!(index.unit_count(), 2);
        assert!(index.search("modules").is_empty());
        assert!(index.average_length() > 0.0);
    }

    #[test]
    fn unknown_terms_produce_no_hits() {
        assert!(index().search("nonexistent").is_empty());
        assert!(LexicalIndex::default().search("anything").is_empty());
    }

    #[test]
    fn partial_identifiers_retrieve_by_prefix() {
        let index = index();
        let hits = index.search("retriev");
        assert_eq!(
            hits.iter().map(|hit| hit.key.as_str()).collect::<Vec<_>>(),
            vec!["a", "b"],
            "half-typed identifiers reach both units"
        );
        assert_eq!(index.search("unrelat")[0].key, "c");
        assert!(
            index.search("mo").is_empty(),
            "short prefixes do not expand"
        );
    }

    #[test]
    fn an_exact_posting_wins_over_prefix_expansion() {
        let mut index = LexicalIndex::default();
        index.upsert("exact", "fn parse(input: &str)");
        index.upsert("longer", "fn parser(input: &str)");
        let hits = index.search("parse");
        assert_eq!(hits.len(), 1, "`parser` is not a match for `parse`");
        assert_eq!(hits[0].key, "exact");
    }

    #[test]
    fn prefix_expansion_is_bounded() {
        let mut index = LexicalIndex::default();
        for term in 0..20u8 {
            let suffix = format!(
                "{}{}",
                (b'a' + term / 26) as char,
                (b'a' + term % 26) as char
            );
            index.upsert(&format!("u{term:02}"), &format!("paa{suffix}"));
        }
        assert_eq!(index.term_count(), 20);
        let hits = index.search("paa");
        assert_eq!(
            hits.len(),
            MAX_PREFIX_EXPANSIONS,
            "expansion stops at the documented bound"
        );
    }

    #[test]
    fn the_parts_of_one_query_word_must_all_occur() {
        let mut index = LexicalIndex::default();
        index.upsert("bm25", "fn score_bm25(rank: u32)");
        index.upsert("number", "retry after 25 attempts");
        let hits = index.search("bm25");
        assert_eq!(
            hits.iter().map(|hit| hit.key.as_str()).collect::<Vec<_>>(),
            vec!["bm25"],
            "`25` alone is not a `bm25` match"
        );
        assert_eq!(
            hits[0].matched_terms,
            vec!["bm".to_owned(), "25".to_owned()]
        );
    }

    #[test]
    fn distinct_query_words_stay_alternatives() {
        let mut index = LexicalIndex::default();
        index.upsert("alpha", "alpha only");
        index.upsert("beta", "beta only");
        let hits = index.search("alpha beta");
        assert_eq!(hits.len(), 2, "a word's absence does not remove the other");
    }

    #[test]
    fn camel_snake_and_acronym_spellings_match_the_same_token() {
        let mut index = LexicalIndex::default();
        index.upsert("a", "pub struct HybridRetriever;");
        assert_eq!(index.search("hybrid_retriever")[0].key, "a");
        index.upsert("b", "pub fn HTTPResponse(utf8_bytes: &[u8]) {}");
        assert_eq!(index.search("http response")[0].key, "b");
        assert_eq!(index.search("HTTPResponse")[0].key, "b");
        assert_eq!(index.search("utf8")[0].key, "b");
    }

    #[test]
    fn repeated_upserts_leave_no_stale_postings() {
        let mut index = LexicalIndex::default();
        index.upsert("a", "fn first_symbol(alpha: u8)");
        for _ in 0..3 {
            index.upsert("a", "fn second_symbol(beta: u8)");
        }
        assert_eq!(
            index.terms("a"),
            vec![
                ("8", 1),
                ("beta", 1),
                ("fn", 1),
                ("second", 1),
                ("symbol", 1)
            ],
            "the replacement text is the only text left indexed"
        );
        assert_eq!(index.term_count(), 5);
        assert!(index.search("first").is_empty());
        assert_eq!(index.search("second").len(), 1);
    }

    #[test]
    fn scores_are_deterministic_for_equal_inputs() {
        let index = index();
        let first = index.search("hybrid");
        let second = index.search("hybrid");
        assert_eq!(first, second);
        assert_eq!(
            index.related("hybrid", "b", 2).len(),
            1,
            "the excluded unit is filtered out"
        );
        assert_eq!(index.terms("b").len(), 4);
        assert!(index.contains("b"));
    }
}
