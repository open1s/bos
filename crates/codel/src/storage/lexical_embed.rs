//! Built-in lexical embedder and the chunk + embed + pool recipe
//! `semantic_text` uses with it.
//!
//! Ported from three `xerj-ai` modules, merged into one module because the
//! stored codec needs them as a unit and none of them has another consumer
//! here:
//!
//! | Upstream                          | Here                          |
//! |-----------------------------------|-------------------------------|
//! | `xerj-ai/src/chunker.rs`          | [`Chunk`], [`TextChunker`]    |
//! | `xerj-ai/src/local.rs`            | [`DEFAULT_DIMS`], [`local_embed`] |
//! | `xerj-ai/src/semantic_lexical.rs` | [`SEMANTIC_CHUNK_SIZE`] … [`lexical_semantic_vectors`] |
//!
//! The recipe lives next to the codec so the stored-section codec can rebuild
//! the derived vectors from the text instead of persisting them in every
//! stored `_source`. Ingest and regeneration call these functions, so a
//! regenerated vector is bit-identical to the ingested one; the codec only
//! drops a vector after re-deriving it and comparing bits.
//!
//! The embedder is a *feature-hashing* embedder, not a neural model: word
//! unigrams and intra-word character trigrams are hashed into a fixed number
//! of buckets with a signed contribution, then the accumulator is
//! L2-normalised. It is deterministic across processes and restarts, needs no
//! ML runtime and no network.
//!
//! **Changing anything here changes what old stripped segments rehydrate to**,
//! so bump `stored_codec::derived_vectors::MARKER_LEXICAL_V1` if you do. The
//! pinned-vector tests below exist to make such a change fail loudly instead
//! of silently: they re-encode vectors that already-written segments and
//! already-built HNSW graphs hold.

use serde::{Deserialize, Serialize};

// ─────────────────────────────────────────────────────────────────────────────
// Chunking (upstream `xerj-ai/src/chunker.rs`)
// ─────────────────────────────────────────────────────────────────────────────

/// A text chunk produced by [`TextChunker`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Chunk {
    /// The chunk text.
    pub text: String,
    /// Byte offset of the first character in the source document.
    pub start_offset: usize,
    /// Byte offset one past the last character in the source document.
    pub end_offset: usize,
    /// The ID of the parent document (set by the caller).
    pub parent_doc_id: Option<u64>,
    /// 0-based chunk index within the document.
    pub chunk_index: usize,
}

impl Chunk {
    /// Byte length of this chunk.
    pub fn len(&self) -> usize {
        self.end_offset - self.start_offset
    }

    /// Whether the chunk has an empty byte range.
    pub fn is_empty(&self) -> bool {
        self.start_offset == self.end_offset
    }
}

/// Splits text into overlapping chunks, breaking at sentence boundaries
/// when possible.
///
/// Upstream exposes no fallible constructor or method here (`chunk` returns
/// `Vec<Chunk>`), so nothing needed adapting beyond the module path: the
/// `xerj_common::XerjError` import that upstream's module carried was only for
/// an unused `Result` alias. `chunk_size`/`overlap` are asserted in [`new`],
/// which is upstream's own guard against a programmer error.
///
/// [`new`]: TextChunker::new
#[derive(Debug, Clone)]
pub struct TextChunker {
    /// Target chunk size in characters.
    pub chunk_size: usize,
    /// Number of characters to overlap between consecutive chunks.
    pub overlap: usize,
}

impl TextChunker {
    /// Build a chunker. Panics when `overlap >= chunk_size`, as upstream does:
    /// that configuration cannot make forward progress.
    pub fn new(chunk_size: usize, overlap: usize) -> Self {
        assert!(
            overlap < chunk_size,
            "overlap must be smaller than chunk_size"
        );
        Self {
            chunk_size,
            overlap,
        }
    }

    /// Split `text` into chunks.
    ///
    /// Attempts to break at sentence boundaries (`.`, `!`, `?` followed by
    /// whitespace). Falls back to word boundaries, then character boundaries.
    pub fn chunk(&self, text: &str, parent_doc_id: Option<u64>) -> Vec<Chunk> {
        if text.is_empty() {
            return vec![];
        }

        // Work in char indices for correctness with multi-byte UTF-8
        let chars: Vec<(usize, char)> = text.char_indices().collect();
        let char_count = chars.len();

        if char_count <= self.chunk_size {
            return vec![Chunk {
                text: text.to_owned(),
                start_offset: 0,
                end_offset: text.len(),
                parent_doc_id,
                chunk_index: 0,
            }];
        }

        let mut chunks = Vec::new();
        let mut chunk_start_char = 0usize; // char index

        while chunk_start_char < char_count {
            let chunk_end_char = (chunk_start_char + self.chunk_size).min(char_count);

            // Find a good break point near chunk_end_char
            let break_char = if chunk_end_char >= char_count {
                char_count
            } else {
                self.find_sentence_break(&chars, chunk_end_char)
                    .or_else(|| self.find_word_break(&chars, chunk_end_char))
                    .unwrap_or(chunk_end_char)
            };

            let byte_start = chars[chunk_start_char].0;
            let byte_end = if break_char >= char_count {
                text.len()
            } else {
                chars[break_char].0
            };

            let chunk_text = text[byte_start..byte_end].to_owned();
            if !chunk_text.trim().is_empty() {
                chunks.push(Chunk {
                    text: chunk_text,
                    start_offset: byte_start,
                    end_offset: byte_end,
                    parent_doc_id,
                    chunk_index: chunks.len(),
                });
            }

            if break_char >= char_count {
                break;
            }

            // Advance from the ACTUAL break, not by a fixed
            // `chunk_size - overlap` step from the chunk start: when the break
            // landed before `start + chunk_size` (early sentence/word
            // boundary), the fixed step skipped the chars in
            // `break_char..start + step` — up to `chunk_size/4` minus overlap
            // chars (64 with the auto-embed 512/64 defaults) silently absent
            // from every chunk and every passage vector. Starting the next
            // chunk `overlap` chars before the previous chunk's real end
            // guarantees contiguous coverage and exactly `overlap` shared
            // chars. The `max(start + 1)` clamp guarantees forward progress for
            // degenerate configs whose overlap reaches back past the early
            // break.
            chunk_start_char = break_char
                .saturating_sub(self.overlap)
                .max(chunk_start_char + 1);
        }

        // Coverage assertion (debug builds): every non-whitespace char of
        // the input lies inside at least one chunk. Only whitespace may be
        // skipped (whitespace-only chunks are intentionally dropped above).
        debug_assert!(
            {
                let mut covered = vec![false; text.len()];
                for c in &chunks {
                    for b in &mut covered[c.start_offset..c.end_offset] {
                        *b = true;
                    }
                }
                text.char_indices()
                    .all(|(i, ch)| covered[i] || ch.is_whitespace())
            },
            "TextChunker dropped non-whitespace input between chunks"
        );

        chunks
    }

    /// Search backwards from `end_char` for a sentence boundary
    /// (`. `, `! `, `? ` or `.\n`).
    fn find_sentence_break(&self, chars: &[(usize, char)], end_char: usize) -> Option<usize> {
        let search_from = end_char.saturating_sub(self.chunk_size / 4);
        for i in (search_from..end_char).rev() {
            if i + 1 >= chars.len() {
                continue;
            }
            let c = chars[i].1;
            let next = chars[i + 1].1;
            if (c == '.' || c == '!' || c == '?') && (next == ' ' || next == '\n') {
                return Some(i + 2); // start after the punctuation + space
            }
        }
        None
    }

    /// Search backwards from `end_char` for a word boundary (space).
    fn find_word_break(&self, chars: &[(usize, char)], end_char: usize) -> Option<usize> {
        let search_from = end_char.saturating_sub(self.chunk_size / 4);
        for i in (search_from..end_char).rev() {
            if chars[i].1.is_whitespace() {
                return Some(i + 1);
            }
        }
        None
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Deterministic embedder (upstream `xerj-ai/src/local.rs`)
// ─────────────────────────────────────────────────────────────────────────────

/// Default embedding dimensionality for the built-in embedder.
///
/// 384 mirrors the popular `all-MiniLM-L6-v2` output size, so switching from
/// the built-in embedder to a real proxy of that width needs no mapping change.
pub const DEFAULT_DIMS: usize = 384;

/// 64-bit FNV-1a hash — small, fast, stable across platforms.
#[inline]
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x00000100000001b3);
    }
    h
}

/// Accumulate one hashed feature into `acc` with a signed weight. The low bits
/// pick the bucket; one high bit picks the sign (signed hashing reduces the
/// collision bias of unsigned feature hashing).
#[inline]
fn add_feature(acc: &mut [f32], token: &[u8], weight: f32) {
    let dims = acc.len();
    if dims == 0 {
        return;
    }
    let h = fnv1a64(token);
    let idx = (h % dims as u64) as usize;
    let sign = if (h >> 63) & 1 == 0 { 1.0 } else { -1.0 };
    acc[idx] += weight * sign;
}

/// Embed `text` into a deterministic, L2-normalised vector of length `dims`.
///
/// Empty / whitespace-only text (or `dims == 0`) yields an all-zero vector;
/// cosine similarity against a zero vector is defined as 0, so this degrades
/// gracefully rather than panicking.
pub fn local_embed(text: &str, dims: usize) -> Vec<f32> {
    let mut acc = vec![0.0f32; dims];
    if dims == 0 {
        return acc;
    }

    let lower = text.to_lowercase();
    for token in lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
    {
        // Whole-word unigram — the dominant lexical signal.
        add_feature(&mut acc, token.as_bytes(), 1.0);

        // Intra-word character trigrams (padded so word boundaries matter),
        // at a lower weight. These give partial credit to morphological
        // variants (e.g. "run" / "running" share the "run" shingle), which
        // nudges the embedding a little past exact-keyword matching.
        let padded: Vec<char> = std::iter::once('#')
            .chain(token.chars())
            .chain(std::iter::once('#'))
            .collect();
        if padded.len() >= 3 {
            for w in padded.windows(3) {
                let mut buf = [0u8; 12];
                let mut n = 0;
                for &ch in w {
                    let s = ch.len_utf8();
                    ch.encode_utf8(&mut buf[n..]);
                    n += s;
                }
                add_feature(&mut acc, &buf[..n], 0.35);
            }
        }
    }

    // L2-normalise so cosine similarity is length-invariant.
    let norm: f32 = acc.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in acc.iter_mut() {
            *x /= norm;
        }
    }
    acc
}

// ─────────────────────────────────────────────────────────────────────────────
// Chunk + embed + pool recipe (upstream `xerj-ai/src/semantic_lexical.rs`)
// ─────────────────────────────────────────────────────────────────────────────

/// Default chunk size (characters) for auto-embed-on-ingest chunking.
/// There is no per-field chunk parameter, so this is a sensible fixed default
/// (roughly a paragraph).
pub const SEMANTIC_CHUNK_SIZE: usize = 512;
/// Default overlap (characters) between consecutive chunks.
pub const SEMANTIC_CHUNK_OVERLAP: usize = 64;

/// The chunker used by the auto-embed-on-ingest path.
pub fn semantic_chunker() -> TextChunker {
    TextChunker::new(SEMANTIC_CHUNK_SIZE, SEMANTIC_CHUNK_OVERLAP)
}

/// UTF-8 byte offsets of the passages ingest embeds for `text`: the chunker's
/// passages, or the whole text when it cuts one or none. This is the offset
/// list ingest builds and stores in the passage metadata, so a client can size
/// a document before it sends it.
pub fn semantic_passage_offsets(text: &str) -> Vec<(usize, usize)> {
    // A text of at most `SEMANTIC_CHUNK_SIZE` bytes has at most that many
    // chars, so the chunker returns it whole; skip its per-char pass.
    if text.len() <= SEMANTIC_CHUNK_SIZE {
        return vec![(0, text.len())];
    }
    let chunks = semantic_chunker().chunk(text, None);
    if chunks.len() <= 1 {
        return vec![(0, text.len())];
    }
    chunks
        .iter()
        .map(|chunk| (chunk.start_offset, chunk.end_offset))
        .collect()
}

/// L2-normalize each input vector, mean-pool across all of them, then
/// re-normalize the pooled result. Produces a unit-norm vector of the same
/// dimensionality as the inputs (empty input => empty vec). Vectors whose
/// length differs from the first are skipped.
pub fn mean_pool_normalize(vectors: &[Vec<f32>]) -> Vec<f32> {
    let dims = match vectors.first() {
        Some(v) => v.len(),
        None => return Vec::new(),
    };
    let mut acc = vec![0.0f32; dims];
    let mut used = 0usize;
    for v in vectors {
        if v.len() != dims {
            continue;
        }
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            for (a, x) in acc.iter_mut().zip(v.iter()) {
                *a += x / norm;
            }
            used += 1;
        }
    }
    if used > 0 {
        let inv = 1.0 / used as f32;
        for a in acc.iter_mut() {
            *a *= inv;
        }
    }
    // Re-normalize the pooled vector to unit length.
    let norm = acc.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for a in acc.iter_mut() {
            *a /= norm;
        }
    }
    acc
}

/// Chunk `text` and embed each overlapping chunk with the built-in *local*
/// embedder, returning one unit-norm vector per passage. Short text
/// (<= chunk_size) produces a single chunk, so the result is
/// `vec![local_embed(text, dims)]`.
pub fn local_chunk_vectors(text: &str, dims: usize) -> Vec<Vec<f32>> {
    let chunks = semantic_chunker().chunk(text, None);
    if chunks.len() <= 1 {
        return vec![local_embed(text, dims)];
    }
    chunks.iter().map(|c| local_embed(&c.text, dims)).collect()
}

/// A pooled vector plus, for multi-passage text, the per-passage vectors.
pub type LexicalSemanticVectors = (Vec<f32>, Option<Vec<Vec<f32>>>);

/// The vectors ingest persists for one lexical `semantic_text` value: the
/// pooled vector, plus the per-passage vectors when there is more than one
/// passage. One passage is used as-is, several are mean-pooled and
/// re-normalized. `None` for `dims == 0`.
///
/// Empty text is *not* `None`: like upstream, it embeds to the zero vector
/// (`(vec![0.0; dims], None)`), which is the vector ingest writes for an empty
/// field. Only `dims == 0` (no vector space at all) yields `None`.
pub fn lexical_semantic_vectors(text: &str, dims: usize) -> Option<LexicalSemanticVectors> {
    if dims == 0 {
        return None;
    }
    let mut chunks: Vec<Vec<f32>> = local_chunk_vectors(text, dims)
        .into_iter()
        .filter(|v| !v.is_empty())
        .collect();
    match chunks.len() {
        0 => None,
        1 => chunks.pop().map(|pooled| (pooled, None)),
        _ => {
            let pooled = mean_pool_normalize(&chunks);
            Some((pooled, Some(chunks)))
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests (upstream's, plus the determinism / empty-text cases)
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ── chunker ─────────────────────────────────────────────────────────────

    #[test]
    fn short_text_produces_single_chunk() {
        let chunker = TextChunker::new(200, 20);
        let chunks = chunker.chunk("Hello world.", None);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].text, "Hello world.");
        assert_eq!(chunks[0].start_offset, 0);
    }

    #[test]
    fn chunks_cover_full_text() {
        let text = "The quick brown fox jumps over the lazy dog. ".repeat(20);
        let chunker = TextChunker::new(100, 20);
        let chunks = chunker.chunk(&text, Some(42));

        // Every character should be covered by at least one chunk
        for chunk in &chunks {
            assert!(!chunk.text.is_empty());
            assert_eq!(chunk.text, text[chunk.start_offset..chunk.end_offset]);
        }

        // Parent doc ID is propagated
        for chunk in &chunks {
            assert_eq!(chunk.parent_doc_id, Some(42));
        }
    }

    #[test]
    fn overlap_creates_overlap_in_content() {
        let text = "word ".repeat(100);
        let chunker = TextChunker::new(50, 10);
        let chunks = chunker.chunk(&text, None);

        // Consecutive chunks should have some shared content
        if chunks.len() >= 2 {
            let a_end = chunks[0].end_offset;
            let b_start = chunks[1].start_offset;
            // b_start should be before a_end (overlap)
            assert!(
                b_start < a_end,
                "expected overlap: chunk[0] ends at {a_end}, chunk[1] starts at {b_start}"
            );
        }
    }

    #[test]
    fn chunk_indices_are_sequential() {
        let text = "sentence one. sentence two. sentence three. ".repeat(10);
        let chunker = TextChunker::new(80, 15);
        let chunks = chunker.chunk(&text, None);
        for (i, chunk) in chunks.iter().enumerate() {
            assert_eq!(chunk.chunk_index, i);
        }
    }

    #[test]
    fn empty_text_returns_empty() {
        let chunker = TextChunker::new(100, 10);
        assert!(chunker.chunk("", None).is_empty());
    }

    /// Every non-whitespace byte of `text` must be covered by at least one
    /// chunk's `[start_offset, end_offset)` range. (Whitespace-only regions
    /// may legitimately be skipped: whitespace-only chunks are dropped.)
    fn assert_full_coverage(text: &str, chunks: &[Chunk], ctx: &str) {
        let mut covered = vec![false; text.len()];
        for c in chunks {
            for b in &mut covered[c.start_offset..c.end_offset] {
                *b = true;
            }
        }
        let bytes = text.as_bytes();
        let dropped: Vec<usize> = covered
            .iter()
            .enumerate()
            .filter(|(i, cov)| !**cov && !bytes[*i].is_ascii_whitespace())
            .map(|(i, _)| i)
            .collect();
        assert!(
            dropped.is_empty(),
            "{ctx}: chunker dropped {} non-whitespace byte(s); first gap at byte {} ({:?}...)",
            dropped.len(),
            dropped[0],
            &text[dropped[0]..(dropped[0] + 24).min(text.len())]
        );
    }

    /// Regression: the chunker must not advance by a fixed
    /// `chunk_size - overlap` step from the chunk START when the chunk
    /// actually ENDED earlier at a sentence/word break, which silently omitted
    /// the bytes between the actual break and the fixed step — up to
    /// `chunk_size/4 - overlap` chars per boundary (64 with the auto-embed
    /// 512/64 defaults). Those bytes appeared in no chunk and therefore in
    /// no passage vector.
    #[test]
    fn no_text_dropped_after_early_sentence_break() {
        // Layout (single-byte chars so byte == char offsets):
        //   [0..390)   words, ending with '.' at 390 and ' ' at 391
        //   [392..600) one unbroken run of 'z' (no space, no period)
        // With chunk_size=512/overlap=64 the sentence-break search window
        // for the first chunk is [384..512): the only break is at 392, so
        // chunk 0 = [0..392). The fixed-step advance then started chunk 1
        // at 448, dropping the 56 bytes [392..448) forever.
        let mut text = String::new();
        while text.len() < 385 {
            text.push_str("lorem ipsum dolor sit amet consectetur ");
        }
        text.truncate(390);
        text.push('.');
        text.push(' ');
        while text.len() < 600 {
            text.push('z');
        }
        let chunker = TextChunker::new(512, 64);
        let chunks = chunker.chunk(&text, None);
        assert_full_coverage(&text, &chunks, "early-sentence-break");
    }

    /// Coverage must hold across assorted chunk_size/overlap combinations
    /// and break-density profiles (sentence-heavy, word-only, break-free).
    #[test]
    fn full_coverage_across_configs() {
        let sentence_heavy = "The quick brown fox jumps over the lazy dog. ".repeat(60);
        let word_only = "wordy ".repeat(400);
        let break_free = "x".repeat(2000);
        let mixed = format!(
            "{}{}{}",
            "Intro sentence here. ",
            "y".repeat(700),
            " Tail words follow the blob. ".repeat(30)
        );
        for text in [&sentence_heavy, &word_only, &break_free, &mixed] {
            for (cs, ov) in [
                (512, 64),
                (100, 20),
                (80, 15),
                (64, 0),
                (50, 10),
                (256, 128),
            ] {
                let chunks = TextChunker::new(cs, ov).chunk(text, None);
                assert_full_coverage(text, &chunks, &format!("cs={cs} ov={ov}"));
            }
        }
    }

    #[test]
    fn unicode_text_handled() {
        let text = "日本語のテキストは正しく分割される必要があります。".repeat(5);
        let chunker = TextChunker::new(30, 5);
        let chunks = chunker.chunk(&text, None);
        // Just verify it doesn't panic and produces valid UTF-8
        for chunk in &chunks {
            assert!(!chunk.text.is_empty());
            // verify byte offsets produce valid UTF-8
            let _ = text[chunk.start_offset..chunk.end_offset].len();
        }
    }

    // ── deterministic embedder ──────────────────────────────────────────────

    fn dot(a: &[f32], b: &[f32]) -> f32 {
        a.iter().zip(b).map(|(x, y)| x * y).sum()
    }

    #[test]
    fn dims_and_determinism() {
        let a = local_embed("the quick brown fox", 128);
        let b = local_embed("the quick brown fox", 128);
        assert_eq!(a.len(), 128);
        assert_eq!(a, b, "embedding must be deterministic");
    }

    /// The codec compares a re-derived vector bit-for-bit against the stored
    /// one before dropping it, so identical text+dims must reproduce identical
    /// bits within one process and across calls that interleave other work.
    #[test]
    fn embedding_is_bit_deterministic_for_same_text_and_dims() {
        for text in [
            "",
            "   ",
            "a short note about rust",
            "Grüße aus Köln — façade, naïve café",
            "日本語のテキスト 中文文本 한국어 텍스트 🚀",
        ] {
            for dims in [1usize, 8, DEFAULT_DIMS] {
                let first = local_embed(text, dims);
                // Interleave unrelated embeddings to rule out shared state.
                let _ = local_embed(&format!("unrelated {text}"), dims + 7);
                let second = local_embed(text, dims);
                assert_eq!(first.len(), dims);
                assert!(
                    first
                        .iter()
                        .zip(&second)
                        .all(|(a, b)| a.to_bits() == b.to_bits()),
                    "local_embed({text:?}, {dims}) moved between calls"
                );
            }
        }
    }

    /// Deliberately independent of [`fnv1a64`] so that changing the embedder's
    /// hash cannot silently move the checksum with it.
    fn djb2_over_bits(v: &[f32]) -> u64 {
        let mut h: u64 = 5381;
        for x in v {
            for byte in x.to_le_bytes() {
                h = h.wrapping_mul(33) ^ byte as u64;
            }
        }
        h
    }

    /// GOLDEN VECTOR — do not "fix" this by re-recording the constants.
    ///
    /// The lexical backend is the default one, and it advertises itself as
    /// `resumable: true`, so an autoindex run may resume straight across a
    /// restart. Changing the tokenizer, the trigram padding, the feature
    /// weights, the hash seed or the normalisation would move every vector
    /// into a new space while that identity stayed byte-identical, and a
    /// resumed run would mix the two spaces.
    ///
    /// If this test fails, the lexical vector space changed. The fix is to
    /// bump the `lexical-feature-hash` identity version upstream and to bump
    /// `stored_codec::derived_vectors::MARKER_LEXICAL_V1` here (so old stripped
    /// segments fail closed instead of rehydrating into the new space), and
    /// only then re-record the constants below.
    #[test]
    fn lexical_vector_space_is_frozen() {
        let v = local_embed(
            "quarterly revenue increased in the london office",
            DEFAULT_DIMS,
        );
        assert_eq!(v.len(), DEFAULT_DIMS);

        // Whole-vector fingerprint: catches any change to any bucket.
        assert_eq!(
            djb2_over_bits(&v),
            14262738046721457820,
            "the lexical vector space changed; see this test's doc comment"
        );

        // A few exact buckets, so a failure says *what* moved rather than just
        // that a checksum differs. Bit-exact: these are IEEE-754 f32 results
        // of a fixed sequence of adds and one divide, so they are reproducible
        // across platforms.
        for (index, expected) in [
            (0usize, 0.09425097f32),
            (43, 0.09425097),
            (120, -0.09425097),
            (123, 0.26928848),
        ] {
            assert_eq!(
                v[index], expected,
                "bucket {index} moved: {} != {expected}",
                v[index]
            );
        }
    }

    #[test]
    fn l2_normalised() {
        let v = local_embed("hello world of vectors", DEFAULT_DIMS);
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-4, "expected unit norm, got {norm}");
    }

    #[test]
    fn empty_text_is_zero_vector() {
        let v = local_embed("   ", 64);
        assert_eq!(v.len(), 64);
        assert!(v.iter().all(|x| *x == 0.0));
    }

    #[test]
    fn zero_dims_is_empty() {
        assert!(local_embed("anything", 0).is_empty());
    }

    #[test]
    fn paraphrase_ranks_above_unrelated() {
        // A paraphrase sharing vocabulary must be closer (higher cosine) than
        // a topically-unrelated sentence — the property `semantic_text` relies
        // on for kNN retrieval.
        let dims = DEFAULT_DIMS;
        let doc_relevant = local_embed("a hungry dog chased the ball across the green park", dims);
        let doc_unrelated = local_embed(
            "investors sold technology shares amid rising interest rates",
            dims,
        );
        let query = local_embed("a dog ran after a ball in the park", dims);

        let sim_relevant = dot(&query, &doc_relevant);
        let sim_unrelated = dot(&query, &doc_unrelated);
        assert!(
            sim_relevant > sim_unrelated,
            "relevant {sim_relevant} should beat unrelated {sim_unrelated}"
        );
    }

    // ── chunk + embed + pool recipe ─────────────────────────────────────────

    #[test]
    fn passage_offsets_match_the_chunker_on_both_sides_of_the_fast_path() {
        let multibyte = "é".repeat(300); // 600 bytes, 300 chars: one passage
        let long = "Word after word. ".repeat(100);
        for text in ["", "short", multibyte.as_str(), long.as_str()] {
            let chunks = semantic_chunker().chunk(text, None);
            let expected: Vec<(usize, usize)> = if chunks.len() <= 1 {
                vec![(0, text.len())]
            } else {
                chunks
                    .iter()
                    .map(|c| (c.start_offset, c.end_offset))
                    .collect()
            };
            assert_eq!(
                semantic_passage_offsets(text),
                expected,
                "{} bytes",
                text.len()
            );
        }
        assert!(semantic_passage_offsets(&long).len() > 1);
    }

    #[test]
    fn short_text_is_one_unpooled_passage() {
        let (pooled, chunks) = lexical_semantic_vectors("a short passage", 16).unwrap();
        assert!(chunks.is_none());
        assert_eq!(pooled, local_embed("a short passage", 16));
    }

    #[test]
    fn long_text_pools_its_passages() {
        let text = "lorem ipsum dolor sit amet ".repeat(60);
        let (pooled, chunks) = lexical_semantic_vectors(&text, 32).unwrap();
        let chunks = chunks.expect("long text has several passages");
        assert!(chunks.len() > 1);
        assert_eq!(pooled, mean_pool_normalize(&chunks));
        assert!(lexical_semantic_vectors(&text, 0).is_none());
    }

    /// `None` means "no vector space", not "no text": `dims == 0` is the only
    /// way to get it. Empty text must keep producing the zero vector that
    /// ingest writes for an empty field, or a stored empty-text row would stop
    /// matching the vector the codec derives for it.
    #[test]
    fn no_vectors_only_for_zero_dims_and_empty_text_is_the_zero_vector() {
        assert!(lexical_semantic_vectors("", 0).is_none());
        assert!(lexical_semantic_vectors("a short passage", 0).is_none());

        let (pooled, chunks) = lexical_semantic_vectors("", 16).expect("empty text still embeds");
        assert_eq!(pooled, vec![0.0f32; 16]);
        assert!(chunks.is_none());

        let (pooled, chunks) = lexical_semantic_vectors("   \n\t ", 8).expect("blank text embeds");
        assert!(pooled.iter().all(|x| *x == 0.0));
        assert!(chunks.is_none());
    }

    /// FNV-1a 64 over the f32 bit patterns of the pooled vector, then each
    /// passage vector (none for single-passage text).
    fn fingerprint((pooled, chunks): &LexicalSemanticVectors) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut feed = |v: &[f32]| {
            for f in v {
                for b in f.to_bits().to_le_bytes() {
                    h ^= u64::from(b);
                    h = h.wrapping_mul(0x0000_0100_0000_01b3);
                }
            }
            // Separator so passage boundaries are part of the hash.
            h ^= 0xff;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        };
        feed(pooled);
        for c in chunks.iter().flatten() {
            feed(c);
        }
        h
    }

    /// Stored segments drop these vectors and rebuild them on read, tagged
    /// `lexical-v1`. If tokenization, case folding, Unicode tables (a
    /// toolchain bump), hashing or chunking change their output, already-written
    /// segments would read back different vectors than the HNSW index holds. A
    /// change here needs a new marker version, not a re-pinned hash.
    #[test]
    fn lexical_v1_vectors_are_pinned() {
        let long_mixed = "Grüße aus Köln. Ünïcödé façade naïve café. Ελληνικά κείμενα. \
                          Кириллица текст. 日本語のテキスト。中文文本。한국어 텍스트. \
                          עברית العربية हिन्दी ไทย. İstanbul ß ǅ ﬁ Ⅻ 𝔘𝔫𝔦𝔠𝔬𝔡𝔢 🚀🎉 "
            .repeat(12);
        let corpus: Vec<(&str, String, usize)> = vec![
            (
                "ascii",
                "Quarterly revenue grew in the storage ledger".into(),
                32,
            ),
            (
                "latin1",
                "Grüße aus Köln — façade, naïve café, ÆØÅ æøå".into(),
                32,
            ),
            ("turkic", "İstanbul ISTANBUL istanbul ıi Iİ".into(), 16),
            ("sharp_s", "STRASSE straße Straße ß ẞ".into(), 16),
            (
                "greek_cyrillic",
                "ΣΊΣΥΦΟΣ σίσυφος Ελληνικά — Москва МОСКВА ёЁ".into(),
                64,
            ),
            ("cjk", "日本語のテキスト 中文文本 한국어 텍스트".into(), 64),
            ("rtl_indic_thai", "עברית العربية हिन्दी ไทย".into(), 32),
            ("compat_marks", "ǅ ﬁ Ⅻ e\u{301} é Å Å 𝔘𝔫𝔦𝔠𝔬𝔡𝔢".into(), 32),
            ("emoji_digits", "🚀🎉 👩‍👩‍👧 ١٢٣ ４５６ 123".into(), 16),
            ("multi_passage_mixed", long_mixed, 32),
        ];
        let got: Vec<(&str, u64)> = corpus
            .iter()
            .map(|(name, text, dims)| {
                let v = lexical_semantic_vectors(text, *dims).unwrap();
                (*name, fingerprint(&v))
            })
            .collect();
        let multi = lexical_semantic_vectors(&corpus[9].1, 32).unwrap();
        assert!(multi.1.as_ref().is_some_and(|c| c.len() > 1));
        let want: &[(&str, u64)] = &[
            ("ascii", 0xb18dc7157381c097),
            ("latin1", 0x5c3d6b7e97441622),
            ("turkic", 0xdbd5eb2aec430f62),
            ("sharp_s", 0x2ddf8010c6cf313d),
            ("greek_cyrillic", 0x67d0ea0cf16331cc),
            ("cjk", 0xf2f4de163e1b3b89),
            ("rtl_indic_thai", 0x08493924a0bb30aa),
            ("compat_marks", 0x36bc49586424f6e8),
            ("emoji_digits", 0x40d6b03c9056dd2b),
            ("multi_passage_mixed", 0x2337850d5df9865d),
        ];
        assert_eq!(got, want, "lexical-v1 embeddings drifted");
    }
}
