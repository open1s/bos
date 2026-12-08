//! The xerj analysis and scoring features are available in codel.
//!
//! The modules are clones of `xerj-fts`'s `analyzer.rs` and `bm25.rs` plus the
//! part of `xerj-common`'s `normalizer.rs` the analysis validator calls, so
//! these tests exercise the upstream behaviour through codel's public API. A
//! clone that stops compiling or stops behaving like the upstream feature is
//! what they catch; the upstream tests themselves are compiled inside the
//! modules.

use std::sync::Arc;

use codel::analysis::{
    AnalyzerPipeline, AnalyzerRegistry, AsciiFoldingFilter, EdgeNGramTokenizer, KeywordTokenizer,
    LowercaseFilter, NGramTokenizer, ShingleFilter, StandardTokenizer, SynonymFilter, TokenFilter,
    Tokenizer, WordDelimiterFilter, fold_traditional_han,
};
use codel::bm25::Bm25Scorer;
use codel::normalizer::{KeywordNormalizer, NormalizerFilter, unsupported_declared_normalizers};
use serde_json::json;

fn registry() -> AnalyzerRegistry {
    AnalyzerRegistry::with_defaults()
}

#[test]
fn the_registry_registers_the_upstream_analyzers() {
    let registry = registry();
    for name in [
        "standard",
        "english",
        "whitespace",
        "keyword",
        "lowercase",
        "stemmer",
        "stop",
        "cjk",
        "thai",
        "icu_folding",
        "ecommerce",
        "code",
    ] {
        assert!(registry.get_analyzer(name).is_some(), "missing {name}");
    }
}

#[test]
fn standard_analyzer_splits_and_lowercases() {
    let standard = registry().standard();
    assert_eq!(
        standard.analyze_to_terms("The Quick Brown Foxes!"),
        vec!["the", "quick", "brown", "foxes"]
    );
}

#[test]
fn english_analyzer_stems_and_drops_stop_words() {
    let english = registry().get_analyzer("english").expect("registered");
    assert_eq!(
        english.analyze_to_terms("The Quick Brown Foxes"),
        vec!["quick", "brown", "fox"]
    );
}

#[test]
fn the_code_analyzer_keeps_the_identifier_and_its_sub_words() {
    let code = registry().get_analyzer("code").expect("registered");
    assert_eq!(
        code.analyze_to_terms("HybridRetriever"),
        vec!["hybrid", "retriever", "hybridretriever"]
    );
    assert_eq!(
        code.analyze_to_terms("chunk_id_2"),
        vec!["chunk", "id", "2", "chunk_id_2"]
    );
}

#[test]
fn cjk_analyzer_bigrams_han_text() {
    let cjk = registry().get_analyzer("cjk").expect("registered");
    assert_eq!(cjk.analyze_to_terms("東京都"), vec!["東京", "京都"]);
    assert_eq!(fold_traditional_han('經'), '经');
}

#[test]
fn tokenizers_produce_the_documented_tokens() {
    assert_eq!(
        StandardTokenizer.tokenize("a-b c_d").len(),
        3,
        "Unicode word boundaries separate punctuation but not `_`"
    );
    assert_eq!(KeywordTokenizer.tokenize("a b").len(), 1);
    let ngram = NGramTokenizer::new(2, 3);
    assert_eq!(
        ngram
            .tokenize("hello")
            .into_iter()
            .map(|token| token.text)
            .collect::<Vec<_>>(),
        vec!["he", "hel", "el", "ell", "ll", "llo", "lo"]
    );
    let edge = EdgeNGramTokenizer::new(1, 3);
    assert_eq!(
        edge.tokenize("hello")
            .into_iter()
            .map(|token| token.text)
            .collect::<Vec<_>>(),
        vec!["h", "he", "hel"]
    );
}

#[test]
fn filters_apply_their_documented_transformations() {
    let folded = AsciiFoldingFilter
        .filter(LowercaseFilter.filter(StandardTokenizer.tokenize("Crème BRÛLÉE")));
    assert_eq!(
        folded
            .into_iter()
            .map(|token| token.text)
            .collect::<Vec<_>>(),
        vec!["creme", "brulee"]
    );

    let synonyms = SynonymFilter::new(&["fast,quick,speedy"]);
    let expanded = synonyms.filter(LowercaseFilter.filter(StandardTokenizer.tokenize("fast")));
    assert_eq!(
        expanded
            .into_iter()
            .map(|token| token.text)
            .collect::<Vec<_>>(),
        vec!["fast", "quick", "speedy"]
    );

    let shingles = ShingleFilter::new(2)
        .filter(LowercaseFilter.filter(StandardTokenizer.tokenize("the quick brown")));
    assert_eq!(
        shingles
            .into_iter()
            .map(|token| token.text)
            .collect::<Vec<_>>(),
        vec!["the", "quick", "brown", "the quick", "quick brown"]
    );

    let delimited =
        WordDelimiterFilter::new().filter(StandardTokenizer.tokenize("parseHTTPHeaders"));
    assert_eq!(
        delimited
            .into_iter()
            .map(|token| token.text)
            .collect::<Vec<_>>(),
        vec!["parse", "HTTP", "Headers", "parseHTTPHeaders"]
    );
}

#[test]
fn a_custom_analyzer_can_be_declared_from_index_settings() {
    let mut registry = registry();
    registry.apply_settings(&json!({
        "analysis": {
            "tokenizer": {"trigram": {"type": "ngram", "min_gram": 3, "max_gram": 3}},
            "filter": {"fold": {"type": "asciifolding"}},
            "analyzer": {"trigram_fold": {
                "type": "custom",
                "tokenizer": "trigram",
                "filter": ["lowercase", "fold"]
            }}
        }
    }));
    let analyzer = registry.get_analyzer("trigram_fold").expect("declared");
    assert_eq!(analyzer.analyze_to_terms("ÀÉÎ"), vec!["aei"]);
}

#[test]
fn bm25_scores_the_way_the_formula_says() {
    let scorer = Bm25Scorer::new(100.0, 10);
    assert!(scorer.idf(1) > scorer.idf(9), "rarer terms weigh more");
    assert!(scorer.score_term(1, 3, 100) > scorer.score_term(1, 1, 100));
    assert!(scorer.score_term(1, 3, 100) > scorer.score_term(1, 3, 1000));
    let params = Bm25Scorer::with_params(2.0, 0.5, 100.0, 10);
    assert!((params.k1 - 2.0).abs() < f32::EPSILON);
}

#[test]
fn keyword_normalizers_fold_the_way_the_declaration_says() {
    let lowercase = KeywordNormalizer::resolve("lowercase", None).expect("builtin");
    assert_eq!(lowercase.normalize("ABC"), "abc");

    let analysis = json!({
        "normalizer": {"folding": {"filter": ["asciifolding", "trim"]}},
        "filter": {"asciifolding": {"type": "asciifolding"}}
    });
    let folding = KeywordNormalizer::resolve("folding", Some(&analysis)).expect("declared");
    assert_eq!(
        folding.filters,
        vec![NormalizerFilter::Asciifolding, NormalizerFilter::Trim]
    );
    assert_eq!(folding.normalize("  Ærø  "), "AEro");

    assert!(unsupported_declared_normalizers(&analysis).is_empty());
    let unsupported = json!({"normalizer": {"bad": {"filter": ["german_normalization"]}}});
    assert_eq!(unsupported_declared_normalizers(&unsupported).len(), 1);
}

#[test]
fn a_pipeline_runs_the_tokenizer_then_the_filters() {
    let pipeline = AnalyzerPipeline::new(
        vec![],
        Arc::new(StandardTokenizer),
        vec![Arc::new(LowercaseFilter)],
    );
    assert_eq!(pipeline.analyze_to_terms("One Two"), vec!["one", "two"]);
}
