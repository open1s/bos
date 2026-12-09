//! Cached source documents and compiled Tree-sitter queries.
//!
//! Every syntax answer used to re-read and re-parse the file it was asked
//! about: one `view=tree` read a file once per level it printed, and a second
//! `ast_query` on the same file paid for the read, the parse and the query
//! compilation again. A document is therefore memoized by the identity the
//! workspace manifest already trusts - its length and modification time - and a
//! compiled query by its language and text, so a repeated call re-uses the
//! bytes, the tree and the compiled query instead of rebuilding them.
//!
//! The cache is interior-mutable on purpose: a host holds one `Documents`
//! beside its graph cache and hands it out as `&Documents`, which keeps a
//! borrow from a graph answer and a cache lookup from colliding. Both caches
//! are bounded and evict the least recently used entry.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use codel::classification::{LanguageId, classify_path};
use codel::syntax::LanguageProvider;
use codel::{GrammarProvider, PythonProvider, RustProvider, TypeScriptProvider};
use tree_sitter::{Query, Tree};

/// Documents kept before the least recently used one is dropped.
const DOCUMENT_LIMIT: usize = 64;
/// Compiled queries kept before the least recently used one is dropped.
const QUERY_LIMIT: usize = 64;

/// One source document as the cache holds it.
struct Document {
    /// Bytes as read; a query matches against these, so the offsets are the
    /// ones the parsed tree carries.
    source: Arc<[u8]>,
    /// Length the bytes were read at.
    len: u64,
    /// Modification time the bytes were read at, when the filesystem has one.
    modified: Option<SystemTime>,
    /// Parsed tree, when the path has a provider.
    tree: Option<Tree>,
    /// Grammar the tree was parsed with.
    language: Option<tree_sitter::Language>,
    /// Classified language, for callers that report it.
    language_id: Option<LanguageId>,
    /// Access counter, for least-recently-used eviction.
    used: u64,
}

/// Counters a host can report or a test can assert on.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CacheStats {
    /// Documents answered from the cache.
    pub hits: u64,
    /// Documents read and parsed.
    pub misses: u64,
    /// Compiled queries answered from the cache.
    pub query_hits: u64,
    /// Queries compiled.
    pub query_misses: u64,
}

/// One document handed to a caller.
pub struct ParsedDocument {
    /// Bytes of the file.
    pub source: Arc<[u8]>,
    /// Classified language, when this build classifies the path.
    pub language_id: Option<LanguageId>,
    /// Grammar, when a provider handles the language.
    pub language: Option<tree_sitter::Language>,
    /// Parsed tree, when a provider handles the language.
    pub tree: Option<Tree>,
    /// Whether the answer came from the cache.
    pub cached: bool,
}

struct Inner {
    documents: HashMap<PathBuf, Document>,
    queries: HashMap<(LanguageId, String), Arc<Query>>,
    query_used: HashMap<(LanguageId, String), u64>,
    tick: u64,
    document_limit: usize,
    query_limit: usize,
    stats: CacheStats,
}

/// Source documents, parse trees and compiled queries, memoized by identity.
///
/// Cloning shares the cache: a host keeps one handle and hands a clone to a
/// call that already borrows its graph, so the borrow checker never forces a
/// second cache.
#[derive(Clone)]
pub struct Documents {
    inner: Arc<Mutex<Inner>>,
}

impl Default for Documents {
    fn default() -> Self {
        Self::new()
    }
}

impl Documents {
    /// A cache sized for one editor-sized workspace view.
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(DOCUMENT_LIMIT, QUERY_LIMIT)
    }

    /// A cache with explicit entry limits. A limit of zero disables that cache.
    #[must_use]
    pub fn with_limits(documents: usize, queries: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                documents: HashMap::new(),
                queries: HashMap::new(),
                query_used: HashMap::new(),
                tick: 0,
                document_limit: documents,
                query_limit: queries,
                stats: CacheStats::default(),
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A poisoned lock means a previous holder panicked while the cache was
        // borrowed; the entries are plain data, so the guard is still usable and
        // a syntax question is not worth failing over it.
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Bytes of one workspace-relative source file.
    ///
    /// # Errors
    ///
    /// Returns the filesystem error when the file cannot be read.
    pub fn source(&self, root: &Path, relative: &Path) -> Result<Arc<[u8]>, String> {
        Ok(self.parsed(root, relative)?.source)
    }

    /// Bytes and parse tree of one workspace-relative source file.
    ///
    /// The tree is `None` when no provider handles the classified language; the
    /// bytes are still returned so a caller that only needs the source does not
    /// have to ask twice.
    ///
    /// # Errors
    ///
    /// Returns the filesystem error when the file cannot be read, or the parser
    /// error when the grammar rejects the input.
    pub fn parsed(&self, root: &Path, relative: &Path) -> Result<ParsedDocument, String> {
        let absolute = root.join(relative);
        let metadata = std::fs::metadata(&absolute).ok();
        let identity = metadata
            .as_ref()
            .map(|metadata| (metadata.len(), metadata.modified().ok()));
        let mut inner = self.lock();
        let fresh = identity.is_some_and(|(len, modified)| {
            inner
                .documents
                .get(&absolute)
                .is_some_and(|document| document.len == len && document.modified == modified)
        });
        if fresh {
            inner.stats.hits = inner.stats.hits.saturating_add(1);
            inner.tick = inner.tick.saturating_add(1);
            let tick = inner.tick;
            let document = inner
                .documents
                .get_mut(&absolute)
                .expect("a document just matched");
            document.used = tick;
            let hit = ParsedDocument {
                source: Arc::clone(&document.source),
                language_id: document.language_id,
                language: document.language.clone(),
                tree: document.tree.clone(),
                cached: true,
            };
            trace_document(&absolute, hit.cached);
            return Ok(hit);
        }
        let bytes: Arc<[u8]> = std::fs::read(&absolute)
            .map_err(|error| error.to_string())?
            .into();
        inner.stats.misses = inner.stats.misses.saturating_add(1);
        let language_id = classify_path(relative).language;
        let language = provider_language(relative);
        let tree = match &language {
            Some(language) => {
                let mut parser = tree_sitter::Parser::new();
                parser
                    .set_language(language)
                    .map_err(|error| error.to_string())?;
                Some(
                    parser
                        .parse(&bytes[..], None)
                        .ok_or_else(|| "parser returned no tree".to_owned())?,
                )
            }
            None => None,
        };
        // A file whose metadata could not be read has no identity to reuse, so
        // it is answered but not remembered.
        if let Some((len, modified)) = identity {
            inner.tick = inner.tick.saturating_add(1);
            let used = inner.tick;
            inner.documents.insert(
                absolute.clone(),
                Document {
                    source: Arc::clone(&bytes),
                    len,
                    modified,
                    tree: tree.clone(),
                    language: language.clone(),
                    language_id,
                    used,
                },
            );
            inner.evict_documents();
        }
        let parsed = ParsedDocument {
            source: bytes,
            language_id,
            language,
            tree,
            cached: false,
        };
        trace_document(&absolute, parsed.cached);
        Ok(parsed)
    }

    /// A compiled Tree-sitter query for one language and query text.
    ///
    /// # Errors
    ///
    /// Returns the parser's message when the query does not compile.
    pub fn compiled_query(
        &self,
        language: &tree_sitter::Language,
        language_id: LanguageId,
        text: &str,
    ) -> Result<Arc<Query>, String> {
        let key = (language_id, text.to_owned());
        let mut inner = self.lock();
        if let Some(query) = inner.queries.get(&key).map(Arc::clone) {
            inner.stats.query_hits = inner.stats.query_hits.saturating_add(1);
            inner.tick = inner.tick.saturating_add(1);
            let tick = inner.tick;
            inner.query_used.insert(key, tick);
            return Ok(query);
        }
        let query = Query::new(language, text).map_err(|error| error.to_string())?;
        inner.stats.query_misses = inner.stats.query_misses.saturating_add(1);
        inner.tick = inner.tick.saturating_add(1);
        let tick = inner.tick;
        let query = Arc::new(query);
        inner.queries.insert(key.clone(), Arc::clone(&query));
        inner.query_used.insert(key, tick);
        inner.evict_queries();
        Ok(query)
    }

    /// Counters since this cache was created.
    #[must_use]
    pub fn stats(&self) -> CacheStats {
        self.lock().stats
    }

    /// Number of documents currently held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().documents.len()
    }

    #[cfg(test)]
    fn document_used(&self, root: &Path, relative: &Path) -> Option<u64> {
        self.lock()
            .documents
            .get(&root.join(relative))
            .map(|document| document.used)
    }
}

/// Report one lookup under `CODEL_TRACE_CACHE`, the switch the server's cache
/// trace already uses.
fn trace_document(absolute: &Path, cached: bool) {
    if std::env::var_os("CODEL_TRACE_CACHE").is_some() {
        eprintln!(
            "codel-trace: document {} {}",
            if cached { "hit" } else { "miss" },
            absolute.display()
        );
    }
}

impl Inner {
    fn evict_documents(&mut self) {
        while self.documents.len() > self.document_limit {
            let Some(victim) = self
                .documents
                .iter()
                .min_by_key(|(_, document)| document.used)
                .map(|(path, _)| path.clone())
            else {
                return;
            };
            self.documents.remove(&victim);
        }
    }

    fn evict_queries(&mut self) {
        while self.queries.len() > self.query_limit {
            let Some(victim) = self
                .query_used
                .iter()
                .filter(|(key, _)| self.queries.contains_key(*key))
                .min_by_key(|(_, used)| **used)
                .map(|(key, _)| key.clone())
            else {
                return;
            };
            self.queries.remove(&victim);
            self.query_used.remove(&victim);
        }
    }
}

/// The Tree-sitter grammar one workspace-relative path is parsed with.
///
/// The bundled providers answer first, then the generic grammar set every other
/// classified language comes from. Both `ast` and the document cache resolve a
/// grammar here, so they cannot disagree about which one a file is parsed with.
#[must_use]
pub fn provider_language(path: &Path) -> Option<tree_sitter::Language> {
    let language = classify_path(path).language?;
    let rust = RustProvider;
    let typescript = TypeScriptProvider;
    let python = PythonProvider;
    let providers: [&dyn LanguageProvider; 3] = [&rust, &typescript, &python];
    if let Some(language) = providers
        .iter()
        .find(|provider| provider.language() == language)
        .and_then(|provider| provider.tree_sitter_language())
    {
        return Some(language);
    }
    GrammarProvider::ALL
        .iter()
        .find(|provider| provider.language() == language)
        .and_then(|provider| provider.tree_sitter_language())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    fn workspace() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().expect("a scratch workspace");
        let root = directory.path().to_path_buf();
        fs::create_dir_all(root.join("src")).expect("a source folder");
        fs::write(root.join("src/a.rs"), "fn alpha() {}\n").expect("a source");
        (directory, root)
    }

    #[test]
    fn a_second_call_reuses_the_bytes_and_the_tree_without_reading_again() {
        let (_directory, root) = workspace();
        let documents = Documents::new();
        let relative = Path::new("src/a.rs");
        let first = documents.parsed(&root, relative).expect("the first parse");
        assert!(!first.cached);
        assert!(first.tree.is_some(), "a Rust source parses");
        assert_eq!(documents.stats().misses, 1);

        let second = documents.parsed(&root, relative).expect("the second parse");
        assert!(second.cached, "the document is served from the cache");
        // The same allocation, not an equal copy: the second call read nothing.
        assert!(Arc::ptr_eq(&first.source, &second.source));
        assert_eq!(&first.source[..], &second.source[..]);
        assert_eq!(documents.stats().hits, 1);
        assert_eq!(documents.stats().misses, 1);
    }

    #[test]
    fn a_rewritten_file_is_read_again() {
        let (_directory, root) = workspace();
        let documents = Documents::new();
        let relative = Path::new("src/a.rs");
        documents.parsed(&root, relative).expect("the first parse");
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(root.join(relative))
            .expect("the source");
        writeln!(file, "fn beta() {{}}").expect("the edit");
        // Length is part of the identity, so the edit is visible even when the
        // filesystem's modification time has not moved.
        let after = documents.parsed(&root, relative).expect("the second parse");
        assert!(!after.cached, "an edited file is parsed again");
        assert!(
            after.source.windows(4).any(|window| window == b"beta"),
            "the cached bytes are the edited ones"
        );
    }

    #[test]
    fn a_touched_entry_survives_eviction_a_cold_one_does_not() {
        let directory = tempfile::tempdir().expect("a scratch workspace");
        let root = directory.path().to_path_buf();
        for name in ["a.rs", "b.rs"] {
            fs::write(
                root.join(name),
                format!("fn {}( ) {{}}\n", name.replace('.', "_")),
            )
            .expect("a source");
        }
        let documents = Documents::with_limits(1, 4);
        documents.parsed(&root, Path::new("a.rs")).expect("a");
        documents.parsed(&root, Path::new("a.rs")).expect("a again");
        documents.parsed(&root, Path::new("b.rs")).expect("b");
        assert_eq!(documents.len(), 1, "the limit bounds the cache");
        assert!(
            documents.document_used(&root, Path::new("b.rs")).is_some(),
            "the newest document is the one kept"
        );
    }

    #[test]
    fn a_compiled_query_is_reused_and_an_invalid_one_is_reported() {
        let documents = Documents::new();
        let (_directory, root) = workspace();
        let parsed = documents
            .parsed(&root, Path::new("src/a.rs"))
            .expect("the parse");
        let language = parsed.language.expect("a grammar");
        let first = documents
            .compiled_query(
                &language,
                LanguageId::Rust,
                "(function_item name: (identifier) @name)",
            )
            .expect("a compiled query");
        let second = documents
            .compiled_query(
                &language,
                LanguageId::Rust,
                "(function_item name: (identifier) @name)",
            )
            .expect("the cached query");
        assert!(Arc::ptr_eq(&first, &second), "the query is not rebuilt");
        assert_eq!(documents.stats().query_hits, 1);
        assert_eq!(documents.stats().query_misses, 1);
        assert!(
            documents
                .compiled_query(&language, LanguageId::Rust, "(nonsense")
                .is_err(),
            "an invalid query is still an error"
        );
    }
}
