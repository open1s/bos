//! Shard and snapshot layer.
//!
//! A shard is one directory holding a set of immutable segments plus a manifest.
//! A snapshot is an immutable, point-in-time view of that shard — the segment
//! list and the delete set as they were when the snapshot was published.
//!
//! Upstream (`xerj-storage/src/index_store.rs`) keeps the same split but adds a
//! WAL, an in-memory memtable, doc-values columns and object-store backends. The
//! semantics ported here are the ones that make concurrent readers safe:
//!
//! - **Publish, never mutate.** Segments are immutable. A write appends a
//!   segment (or a tombstone-only segment) and then publishes a new snapshot;
//!   readers hold an `Arc<ShardSnapshot>` and never observe a half-published
//!   segment list.
//! - **Sequence numbers.** Every write takes the next shard sequence number.
//!   `(seq_no, doc_id)` is the whole resolution rule: the highest sequence
//!   number wins, so an update is a new doc plus a tombstone on the old one, and
//!   a delete is a tombstone that outlives any older copy in a merged segment.
//! - **Durability before publication.** A segment is written to `*.tmp`,
//!   fsynced, renamed, and its directory fsynced before the snapshot that
//!   references it is published. The manifest is rewritten the same way.
//!
//! ## Layout
//!
//! ```text
//! <shard dir>/
//!   manifest.json        segment list + generation + max seq (atomic rename)
//!   <uuid>.seg           immutable segment (cloned xerj segment format)
//!   <uuid>.sidx          skip index side-car
//! ```
//!
//! ## What a stored document is
//!
//! The `Stored` section of a segment is the upstream columnar stored-field
//! frame ([`crate::storage::stored_codec`]) over canonical
//! `{"_id", "_seq_no", "_source"}` rows, in segment-local ordinal order. A
//! segment written before the codec landed holds this crate's own `StoredDoc`
//! JSON array instead, and both shapes are read.
//!
//! Next to `Stored` a segment may carry a `Columns` section: doc values per
//! field, built by [`crate::storage::doc_values`], so a range or term query can
//! filter a segment without hydrating its bodies. A tombstone segment carries
//! only a `Tombstones` section, encoded with the xerj `ZTB2` codec from
//! [`crate::storage::segment`].
//!
//! ## Read path
//!
//! Nothing here decodes a whole segment to answer a narrower question. A column
//! filter hydrates the identity columns of the matched rows only
//! ([`stored_codec::decode_stored_v2_rows_projected`] with no projected fields),
//! a point read asks the segment's `.sidx` side-car for the row
//! [`ShardSnapshot::doc`] resolved and hydrates just that one, and
//! [`ShardSnapshot::live_documents`] decodes each segment once instead of once
//! per document. A segment written before the columnar codec, or a frame the
//! selective decoder cannot split, falls back to the whole-frame decode, so both
//! on-disk shapes answer the same.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::storage::doc_values::{self, Column};
use crate::storage::merge::{MergePolicy, SizeTieredMergePolicy};
use crate::storage::segment::{
    SectionType, SegmentId, SegmentMeta, SegmentReader, SegmentWriter, StoredSkipIndex,
    decode_tombstones_v2, encode_tombstones_v2,
};
use crate::storage::term_index::TermIndex;
use crate::storage::{Result, SeqNo, StorageError, stored_codec};

/// Current manifest format version.
pub const MANIFEST_FORMAT_VERSION: u16 = 1;

/// Segment schema version written by this build.
pub const SHARD_SCHEMA_VERSION: u32 = 1;

/// Manifest file name inside a shard directory.
pub const MANIFEST_FILE: &str = "manifest.json";

// ── Stored document ───────────────────────────────────────────────────────────

/// One document as it lives in a segment's `Stored` section.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredDoc {
    /// Stable document identity (`doc_id`). The highest sequence number wins.
    pub id: String,
    /// The body the caller indexed.
    pub source: Value,
    /// Sequence number assigned when this copy was written.
    pub seq_no: SeqNo,
}

impl StoredDoc {
    /// A document body with the identity and sequence number it was written at.
    #[must_use]
    pub fn new(id: impl Into<String>, source: Value, seq_no: SeqNo) -> Self {
        Self {
            id: id.into(),
            source,
            seq_no,
        }
    }
}

/// One document whose body was decoded straight into the caller's row type.
///
/// See [`ShardSnapshot::take_all_live_typed`]: the row holds the same identity
/// and envelope [`StoredDoc`] does, with the body in its typed form instead of
/// a `serde_json::Value`.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredTypedDoc<T> {
    /// Stable document identity (`doc_id`). The highest sequence number wins.
    pub id: String,
    /// Top-level fields of the document other than its body.
    pub fields: Value,
    /// The body, parsed straight from JSON into `T`.
    pub body: T,
    /// Sequence number assigned when this copy was written.
    pub seq_no: SeqNo,
}

/// One live row of a typed read: a body decoded while its column was parsed, or
/// a whole document a segment could only hand over as values.
///
/// A generation's segments are written by different builds and hold different
/// shapes - the one-document manifest segment the writer appends behind the
/// graph is constant-coded per column, which is not a row-by-row read - so the
/// reader mixes the two instead of paying the value path for every segment
/// because one of them declined.
#[derive(Debug, Clone, PartialEq)]
pub enum LiveTypedRow<T> {
    /// The body column was parsed straight into `T`.
    Typed(StoredTypedDoc<T>),
    /// The segment could not serve the typed read; its row is still a value.
    Values(StoredDoc),
}

impl<T> LiveRow for LiveTypedRow<T> {
    fn id(&self) -> &str {
        match self {
            Self::Typed(doc) => &doc.id,
            Self::Values(doc) => &doc.id,
        }
    }

    fn seq_no(&self) -> SeqNo {
        match self {
            Self::Typed(doc) => doc.seq_no,
            Self::Values(doc) => doc.seq_no,
        }
    }
}

/// What resolving the live set needs from one decoded row.
///
/// The merge is the same for every row type, so it is written once against
/// this and serves both the value and the typed reader.
trait LiveRow {
    fn id(&self) -> &str;
    fn seq_no(&self) -> SeqNo;
}

impl LiveRow for StoredDoc {
    fn id(&self) -> &str {
        &self.id
    }

    fn seq_no(&self) -> SeqNo {
        self.seq_no
    }
}

impl<T> LiveRow for StoredTypedDoc<T> {
    fn id(&self) -> &str {
        &self.id
    }

    fn seq_no(&self) -> SeqNo {
        self.seq_no
    }
}

fn encode_stored(docs: &[StoredDoc]) -> Result<Vec<u8>> {
    let rows: Vec<(&str, SeqNo, &Value)> = docs
        .iter()
        .map(|doc| (doc.id.as_str(), doc.seq_no, &doc.source))
        .collect();
    Ok(stored_codec::encode_stored_v2_from_values_nojson(&rows))
}

/// `true` when `bytes` is a columnar stored frame (v2/v3/v4 or LZ4) rather than
/// the plain `[StoredDoc]` JSON array this crate used to write.
fn is_stored_frame(bytes: &[u8]) -> bool {
    stored_codec::is_columnar_stored_magic(bytes)
        || bytes.get(..4) == Some(&stored_codec::STORED_LZ4_MAGIC[..])
}

fn decode_stored(bytes: &[u8]) -> Result<Vec<StoredDoc>> {
    // A frame decodes to the canonical `[{_id,_seq_no,_source}]` array; a shard
    // written before the codec landed is already `[{id,source,seq_no}]`.
    let json = if is_stored_frame(bytes) {
        stored_codec::decode_stored(bytes).map_err(|error| StorageError::CorruptSection {
            section: "Stored",
            reason: format!("could not decode the stored frame: {error}"),
        })?
    } else {
        bytes.to_vec()
    };
    let rows: Vec<Value> =
        serde_json::from_slice(&json).map_err(|error| StorageError::CorruptSection {
            section: "Stored",
            reason: format!("could not decode documents: {error}"),
        })?;
    rows.into_iter().map(stored_doc_from_row).collect()
}

fn stored_doc_from_row(row: Value) -> Result<StoredDoc> {
    let corrupt = |reason: String| StorageError::CorruptSection {
        section: "Stored",
        reason,
    };
    if row.get("_id").is_some() {
        let id = row
            .get("_id")
            .and_then(Value::as_str)
            .ok_or_else(|| corrupt("a stored row has a non-string _id".into()))?;
        let seq_no = row
            .get("_seq_no")
            .and_then(Value::as_u64)
            .ok_or_else(|| corrupt(format!("stored row {id} has no _seq_no")))?;
        let source = row.get("_source").cloned().unwrap_or(Value::Null);
        return Ok(StoredDoc::new(id, source, seq_no));
    }
    serde_json::from_value(row)
        .map_err(|error| corrupt(format!("could not decode a document: {error}")))
}

/// Doc-values columns for `docs`, published next to the `Stored` section.
fn stored_columns(docs: &[StoredDoc]) -> BTreeMap<String, Column> {
    let rows: Vec<(&str, SeqNo, &Value)> = docs
        .iter()
        .map(|doc| (doc.id.as_str(), doc.seq_no, &doc.source))
        .collect();
    doc_values::build_columns(&rows)
}

/// Magic of the `Identity` section payload.
const IDENTITY_MAGIC: &[u8; 4] = b"CID1";

/// The `(doc_id, seq_no)` of every row of `docs`, in ordinal order.
///
/// The payload is [`IDENTITY_MAGIC`], the uncompressed body length as a `u32`,
/// and the body behind one zstd frame: a varint row count, then per row a
/// varint id length, the id, and the row's sequence number as a varint. The
/// sequence number is stored next to the id because a reader that resolved a row
/// by identity needs both, and inflating the `Stored` section to learn the
/// second one is what this section exists to avoid.
fn encode_identity(docs: &[StoredDoc]) -> Vec<u8> {
    let mut body = Vec::with_capacity(docs.len() * 24);
    write_varint(&mut body, docs.len() as u64);
    for doc in docs {
        write_varint(&mut body, doc.id.len() as u64);
        body.extend_from_slice(doc.id.as_bytes());
        write_varint(&mut body, doc.seq_no);
    }
    let compressed = zstd::encode_all(&body[..], 1).unwrap_or_else(|_| body.clone());
    let mut payload = Vec::with_capacity(compressed.len() + 8);
    payload.extend_from_slice(IDENTITY_MAGIC);
    payload.extend_from_slice(&(body.len() as u32).to_le_bytes());
    payload.extend_from_slice(&compressed);
    payload
}

/// `(id, seq_no)` for each of `wanted` - sorted and deduplicated - from an
/// `Identity` section payload.
///
/// `None` when the payload is not this section's frame or does not hold every
/// row asked for: the caller then reads the `Stored` section, which is the
/// authority on a row the identity section cannot name.
fn decode_identity_at(bytes: &[u8], wanted: &[usize]) -> Option<(Vec<String>, Vec<SeqNo>)> {
    if bytes.len() < 8 || &bytes[..4] != IDENTITY_MAGIC {
        return None;
    }
    let declared = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    let body = zstd::decode_all(&bytes[8..]).ok()?;
    if body.len() != declared {
        return None;
    }
    let (count, mut position) = read_varint(&body, 0)?;
    let count = usize::try_from(count).ok()?;
    let mut ids = Vec::with_capacity(wanted.len());
    let mut seqs = Vec::with_capacity(wanted.len());
    let mut next = wanted.iter().copied();
    let mut wanted_row = next.next();
    for ordinal in 0..count {
        let (length, id_at) = read_varint(&body, position)?;
        let id_end = id_at.checked_add(usize::try_from(length).ok()?)?;
        let raw = body.get(id_at..id_end)?;
        let (seq_no, after) = read_varint(&body, id_end)?;
        position = after;
        if wanted_row == Some(ordinal) {
            ids.push(std::str::from_utf8(raw).ok()?.to_owned());
            seqs.push(seq_no);
            wanted_row = next.next();
        }
    }
    // A row the section does not hold is one only the stored section can settle.
    if wanted_row.is_some() {
        return None;
    }
    Some((ids, seqs))
}

/// Append `value` as an LEB128 varint.
fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Read the LEB128 varint at `position`, and where the next one starts.
fn read_varint(bytes: &[u8], position: usize) -> Option<(u64, usize)> {
    let mut value = 0u64;
    let mut shift = 0u32;
    let mut at = position;
    loop {
        let byte = *bytes.get(at)?;
        at += 1;
        if shift >= 64 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some((value, at));
        }
        shift += 7;
    }
}

/// Write `docs` into `writer` as a `Stored` section plus, when the bodies have
/// any field, a `Columns` section over the same documents.
fn write_docs(writer: &mut SegmentWriter, docs: &[StoredDoc]) -> Result<()> {
    let encode = std::time::Instant::now();
    writer.add_section(SectionType::Stored, encode_stored(docs)?)?;
    // Identity rides in its own section, beside the bodies rather than inside
    // them: a writer resolving a handful of ordinals - "which documents sit
    // behind these rows" - inflates this instead of every body in the segment.
    writer.add_section(SectionType::Identity, encode_identity(docs))?;
    let encode_ms = encode.elapsed().as_millis();
    // `id -> ordinal` for the `.sidx` side-car, in the order the rows went into
    // the stored section. A point read answers from this without decoding the
    // segment's identity columns; a row too far in to name an ordinal in `u32`
    // is left out, and that id falls back to the scan.
    let index = std::time::Instant::now();
    writer.set_doc_index(
        docs.iter()
            .enumerate()
            .filter_map(|(ordinal, doc)| Some((doc.id.clone(), u32::try_from(ordinal).ok()?))),
    );
    let index_ms = index.elapsed().as_millis();
    let columns_at = std::time::Instant::now();
    let columns = stored_columns(docs);
    let columns_ms = columns_at.elapsed().as_millis();
    if !columns.is_empty() {
        // The term index rides beside the columns in its own section: a lookup
        // by value inflates this instead of the column, which is what makes a
        // "which documents sit behind this path" question cheap on a segment of
        // half a million rows (see `term_index`).
        if let Some(index) = TermIndex::build(&columns) {
            writer.add_section(SectionType::TermIndex, index.encode())?;
        }
        writer.add_section(SectionType::Columns, doc_values::encode_columns(&columns))?;
    }
    if std::env::var_os("CODEL_TIMING").is_some() {
        eprintln!(
            "codel-timing: shard-encode {} ms, shard-sidx {} ms, shard-columns {} ms ({} docs)",
            encode_ms,
            index_ms,
            columns_ms,
            docs.len()
        );
    }
    Ok(())
}

// ── Delete set ────────────────────────────────────────────────────────────────

/// `doc_id -> delete sequence number`, frozen into a snapshot.
///
/// A document is deleted when this map holds a sequence number greater than or
/// equal to the sequence number of every copy of it, which is exactly what
/// "max sequence number wins" means for deletes.
pub type DeleteTable = BTreeMap<String, SeqNo>;

/// `doc_id -> (seq_no, segment)` resolved for one snapshot.
pub type VersionTable = BTreeMap<String, (SeqNo, SegmentId)>;

// ── Snapshot ──────────────────────────────────────────────────────────────────

/// Where one document physically lives in a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocLocation {
    /// Segment that holds this copy.
    pub segment: SegmentId,
    /// Segment-local ordinal of the document.
    pub ordinal: u32,
    /// Sequence number of this copy.
    pub seq_no: SeqNo,
}

/// Immutable point-in-time view of a shard.
///
/// Cheap to clone (one `Arc` bump). Built by [`Shard::snapshot`] and held by
/// readers for the whole duration of a query, so a concurrent write can never
/// pull a segment out from under a reader.
#[derive(Debug)]
pub struct ShardSnapshot {
    generation: u64,
    max_seq_no: SeqNo,
    segments: Vec<Arc<SegmentMeta>>,
    deletes: Arc<DeleteTable>,
    /// Built on first [`ShardSnapshot::doc`] call: reading every `Stored`
    /// section is the expensive part of a snapshot, so a snapshot that is only
    /// counted, or only lists segments, never pays for it.
    versions: OnceLock<Arc<VersionTable>>,
}

impl ShardSnapshot {
    /// Snapshot generation. Increases by one per published write.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Highest sequence number visible in this snapshot.
    #[must_use]
    pub fn max_seq_no(&self) -> SeqNo {
        self.max_seq_no
    }

    /// Segments this snapshot reads, oldest first.
    #[must_use]
    pub fn segments(&self) -> &[Arc<SegmentMeta>] {
        &self.segments
    }

    /// Deletes visible in this snapshot.
    #[must_use]
    pub fn deletes(&self) -> &DeleteTable {
        &self.deletes
    }

    /// `true` when `id`'s copy at `seq_no` is hidden by a delete at or after it.
    ///
    /// The sequence-number form of [`ShardSnapshot::is_deleted`], for a caller
    /// that has already read the copy's sequence number and must ask without
    /// building the version table over the whole generation.
    fn is_deleted_at(&self, id: &str, seq_no: SeqNo) -> bool {
        self.deletes
            .get(id)
            .is_some_and(|delete_seq| *delete_seq >= seq_no)
    }

    /// `true` when `id` was deleted at or after its newest copy.
    #[must_use]
    pub fn is_deleted(&self, id: &str) -> bool {
        self.deletes.get(id).is_some_and(|delete_seq| {
            self.versions()
                .get(id)
                .is_none_or(|(doc_seq, _)| *delete_seq >= *doc_seq)
        })
    }

    /// Total documents written across the segments of this snapshot, before
    /// deletes and before superseded copies are discounted.
    #[must_use]
    pub fn doc_count(&self) -> u64 {
        self.segments.iter().map(|segment| segment.doc_count).sum()
    }

    /// Documents a query can still match: newest copy per id, minus deletes.
    ///
    /// Building this resolves every segment's `Stored` section once, and the
    /// result is cached for the life of the snapshot.
    #[must_use]
    pub fn live_docs(&self) -> usize {
        self.versions()
            .iter()
            .filter(|(id, (doc_seq, _))| {
                self.deletes
                    .get(*id)
                    .is_none_or(|delete_seq| delete_seq < doc_seq)
            })
            .count()
    }

    /// Resolved `doc_id -> (seq_no, segment)` table, built on first use.
    #[must_use]
    pub fn versions(&self) -> &VersionTable {
        self.versions
            .get_or_init(|| Arc::new(build_versions(&self.segments)))
    }

    /// Every live document in the snapshot, newest copy per id, in id order.
    ///
    /// Each segment is decoded once and then answered by id, so the cost is one
    /// pass over the data rather than one pass per document.
    pub fn live_documents(&self) -> Result<Vec<StoredDoc>> {
        self.collect_live_documents(false)
    }

    /// Every live document, moved out of the per-segment decode cache.
    ///
    /// [`live_documents`](Self::live_documents) hands back a copy of every row,
    /// and a deep copy of a few hundred thousand documents costs as much as the
    /// decode that produced them. A loader that does not keep the snapshot
    /// alive for anything else takes the rows instead.
    pub fn take_live_documents(&self) -> Result<Vec<StoredDoc>> {
        self.collect_live_documents(true)
    }

    /// Every live document, resolved in one pass over the segments.
    ///
    /// [`take_live_documents`](Self::take_live_documents) builds the version
    /// table first - one tree entry per id in every segment - and then looks
    /// each live id up in the decode of the segment that won it. A loader that
    /// wants the whole generation pays for both passes. This decodes each
    /// segment once, on the pool, and keeps the copy with the highest sequence
    /// number as the maps merge: the same rows, without the intermediate
    /// table. The rows come back in no particular order.
    pub fn take_all_live(&self) -> Result<Vec<StoredDoc>> {
        // The value reader decodes every segment, so it never declines.
        let rows = self.collect_live(|segment| read_stored(segment).map(Some))?;
        Ok(rows.unwrap_or_default())
    }

    /// Every live document with its body decoded straight into one typed row.
    ///
    /// The live set is resolved exactly as [`take_all_live`](Self::take_all_live)
    /// resolves it, but the named body column is parsed straight into the
    /// caller's row type: a store whose bodies are only ever read as one typed
    /// row never builds a `serde_json::Value` for them and never takes one
    /// apart again. `fields` names the top-level document fields the caller
    /// needs besides the body, and `decode` is handed the document id with the
    /// body's raw JSON, so a type that depends on the document identity is
    /// chosen per row.
    ///
    /// `Ok(None)` when no segment can serve the typed read - a stored section
    /// written before the columnar format, or a body column in a codec that is
    /// not read row by row - and the caller then loads with
    /// [`take_all_live`](Self::take_all_live). A segment that declines on its
    /// own is read as values and mixed in, so one manifest segment the writer
    /// appended with a constant-coded column does not cost the whole graph a
    /// second decode.
    pub fn take_all_live_typed<T, F>(
        &self,
        body_column: &str,
        fields: &[&str],
        decode: F,
    ) -> Result<Vec<LiveTypedRow<T>>>
    where
        T: Send,
        F: Fn(&str, &str) -> std::result::Result<T, StorageError> + Sync,
    {
        let rows = self.collect_live(|segment| {
            let rows = match read_stored_typed(segment, body_column, fields, &decode)? {
                Some(typed) => typed
                    .into_iter()
                    .map(LiveTypedRow::Typed)
                    .collect::<Vec<_>>(),
                None => {
                    let started = std::time::Instant::now();
                    let values = read_stored(segment)?
                        .into_iter()
                        .map(LiveTypedRow::Values)
                        .collect::<Vec<_>>();
                    if std::env::var_os("CODEL_TIMING").is_some() {
                        eprintln!(
                            "codel-timing: segment {} read as values {} ms ({} docs)",
                            segment.id,
                            started.elapsed().as_millis(),
                            values.len()
                        );
                    }
                    values
                }
            };
            Ok(Some(rows))
        })?;
        Ok(rows.unwrap_or_default())
    }

    /// Decode every segment on the pool and resolve the live copy of each id.
    ///
    /// `read` decodes one segment's rows, and `None` means that segment cannot
    /// be read this way: the whole load then declines, because a caller that
    /// picked a reader for its row type cannot mix the two.
    fn collect_live<R, F>(&self, read: F) -> Result<Option<Vec<R>>>
    where
        R: LiveRow + Send,
        F: Fn(&SegmentMeta) -> Result<Option<Vec<R>>> + Sync,
    {
        use rayon::prelude::*;
        let timing = std::env::var_os("CODEL_TIMING").is_some();
        // Each segment is decoded on the pool and merged straight into one map:
        // a per-segment map first would hash and hold every row twice, which for
        // a few hundred thousand documents costs more than the decode.
        let started = std::time::Instant::now();
        let segments: Vec<Result<Option<Vec<R>>>> = self
            .segments
            .par_iter()
            .map(|meta| {
                let segment_started = std::time::Instant::now();
                let read = read(meta);
                if timing {
                    eprintln!(
                        "codel-timing: stored-segment {} docs {} read {} ms",
                        meta.id,
                        meta.doc_count,
                        segment_started.elapsed().as_millis()
                    );
                }
                read
            })
            .collect();
        if timing {
            eprintln!(
                "codel-timing: stored-segments {} wall {} ms",
                self.segments.len(),
                started.elapsed().as_millis()
            );
        }
        let started = std::time::Instant::now();
        // Superseded copies are rare - a generation re-writes the handful of
        // documents an edit moved - so a map over every id pays an allocation
        // and a hash per row for a minority of rows: hash each id once, sort by
        // that hash, and resolve only the runs that collide. Hash order is not
        // id order, so the position each row was read at breaks the tie and
        // keeps "the copy written first wins" for equal sequence numbers.
        let mut rows: Vec<(u64, u32, R)> =
            Vec::with_capacity(usize::try_from(self.doc_count()).unwrap_or(0));
        let mut position = 0u32;
        for docs in segments {
            let Some(docs) = docs? else {
                return Ok(None);
            };
            for doc in docs {
                rows.push((id_hash(doc.id().as_bytes()), position, doc));
                position = position.wrapping_add(1);
            }
        }
        // Order the rows by (id hash, read position) without moving the rows
        // through the sort: a row carries a decoded document, and a comparison
        // sort over a few hundred thousand of those moves far more bytes than
        // the decode it follows. The keys are sixteen bytes each, and the rows
        // themselves are filtered once, in the order they were read.
        let mut order: Vec<(u64, u32, u32)> = rows
            .iter()
            .enumerate()
            .map(|(index, (hash, position, _))| (*hash, *position, index as u32))
            .collect();
        order.sort_unstable();
        let mut keep = vec![true; rows.len()];
        let mut start = 0usize;
        while start < order.len() {
            let hash = order[start].0;
            let mut end = start + 1;
            while end < order.len() && order[end].0 == hash {
                end += 1;
            }
            for index in start..end {
                let slot = order[index].2 as usize;
                let row = &rows[slot];
                // A run of one is the common case: no other row shares its
                // hash, so its id is its own and only a delete can hide it.
                let shadowed = end - start > 1
                    && (start..end).any(|other| {
                        if other == index {
                            return false;
                        }
                        let peer = &rows[order[other].2 as usize];
                        peer.2.id() == row.2.id()
                            && (peer.2.seq_no() > row.2.seq_no()
                                || (peer.2.seq_no() == row.2.seq_no() && other < index))
                    });
                let deleted = self
                    .deletes
                    .get(row.2.id())
                    .is_some_and(|delete_seq| *delete_seq >= row.2.seq_no());
                if shadowed || deleted {
                    keep[slot] = false;
                }
            }
            start = end;
        }
        let mut live = Vec::with_capacity(rows.len());
        for ((_, _, row), keep) in rows.into_iter().zip(keep) {
            if keep {
                live.push(row);
            }
        }
        if timing {
            eprintln!(
                "codel-timing: stored-merge {} ms ({} rows)",
                started.elapsed().as_millis(),
                live.len()
            );
        }
        Ok(Some(live))
    }

    /// Collect live documents, cloning each row unless `take` moves it out.
    fn collect_live_documents(&self, take: bool) -> Result<Vec<StoredDoc>> {
        let mut out = Vec::with_capacity(self.live_docs());
        let mut decoded: HashMap<&str, HashMap<String, StoredDoc>> = HashMap::new();
        for (id, (seq_no, segment_id)) in self.versions() {
            if self
                .deletes
                .get(id)
                .is_some_and(|delete_seq| delete_seq >= seq_no)
            {
                continue;
            }
            let Some(segment) = self.segments.iter().find(|meta| &meta.id == segment_id) else {
                return Err(StorageError::SegmentNotFound(segment_id.clone()));
            };
            let rows = match decoded.entry(segment_id.as_str()) {
                std::collections::hash_map::Entry::Occupied(rows) => rows.into_mut(),
                std::collections::hash_map::Entry::Vacant(slot) => {
                    let docs: Vec<StoredDoc> = read_stored(segment)?;
                    slot.insert(
                        docs.into_iter()
                            .map(|doc| (doc.id.clone(), doc))
                            .collect::<HashMap<String, StoredDoc>>(),
                    )
                }
            };
            // The version table names one copy per id, so the row taken here is
            // the only copy of it this loop can reach.
            let found = if take {
                rows.remove(id)
            } else {
                rows.get(id).cloned()
            };
            if let Some(doc) = found
                && doc.seq_no == *seq_no
            {
                out.push(doc);
            }
        }
        Ok(out)
    }

    /// One live document by id, or `None` when it is absent or deleted.
    ///
    /// The segment's `.sidx` side-car maps the id straight to a segment-local
    /// ordinal, so a point read hydrates one row and never decodes another
    /// body. A segment with no side-car (written before the index, or after a
    /// crash between the two renames) scans its identity columns for the
    /// ordinal instead, and a side-car that names a row holding a different
    /// copy falls back to that same scan, so the index can only make the read
    /// cheaper — never change its answer.
    pub fn doc(&self, id: &str) -> Result<Option<StoredDoc>> {
        let Some((seq_no, segment_id)) = self.versions().get(id) else {
            return Ok(None);
        };
        if self
            .deletes
            .get(id)
            .is_some_and(|delete_seq| delete_seq >= seq_no)
        {
            return Ok(None);
        }
        let Some(segment) = self.segments.iter().find(|meta| &meta.id == segment_id) else {
            return Err(StorageError::SegmentNotFound(segment_id.clone()));
        };
        if let Some(ordinal) = skip_index_ordinal(segment, id)
            && let Some(doc) = read_stored_row(segment, ordinal)?
            && doc.id == *id
            && doc.seq_no == *seq_no
        {
            return Ok(Some(doc));
        }
        let mut ordinals = Vec::new();
        for (ordinal, row_id, row_seq) in read_stored_ids(segment, &segment_ordinals(segment))? {
            if row_id == *id && row_seq == *seq_no {
                ordinals.push(ordinal);
            }
        }
        let Some(ordinal) = ordinals.first().copied() else {
            return Ok(None);
        };
        read_stored_row(segment, ordinal)
    }

    /// The live copies of `ids`, each segment's bodies hydrated once.
    ///
    /// [`doc`](Self::doc) answers one id, so a caller that wants a few hundred
    /// documents pays for the whole stored section once per id: a point read
    /// hydrates its row from an inflated section, and the inflation is the
    /// cost. This groups the ids by segment, resolves their rows through the
    /// `.sidx` side-car (falling back to one pass over the identity columns for
    /// the ids it cannot name), and hydrates every wanted row of a segment in a
    /// single decode. An id the snapshot does not hold live is absent from the
    /// answer, so a caller that needs all of them checks what came back.
    pub fn docs(&self, ids: &[&str]) -> Result<HashMap<String, StoredDoc>> {
        let mut out = HashMap::with_capacity(ids.len());
        let mut wanted: HashMap<&str, Vec<(String, SeqNo)>> = HashMap::new();
        for (id, location) in self.newest_copies(ids) {
            wanted
                .entry(
                    self.segments
                        .iter()
                        .find(|meta| meta.id == location.segment)
                        .map_or("", |meta| meta.id.as_str()),
                )
                .or_default()
                .push((id, location.seq_no));
        }
        for (segment_id, wanted) in wanted {
            let Some(segment) = self.segments.iter().find(|meta| meta.id == segment_id) else {
                return Err(StorageError::SegmentNotFound(segment_id.to_owned()));
            };
            hydrate_segment_rows(segment, &wanted, &mut out)?;
        }
        Ok(out)
    }

    /// Where `id`'s newest copy lives in this snapshot.
    ///
    /// `ordinal` comes from the segment's `.sidx` side-car, so it is the real
    /// segment-local position whenever that segment carries one; a segment
    /// without the side-car leaves it at `0`, which is why a caller that needs
    /// the position must treat it as a hint and re-resolve it.
    #[must_use]
    pub fn locate(&self, id: &str) -> Option<DocLocation> {
        self.versions()
            .get(id)
            .map(|(seq_no, segment)| DocLocation {
                segment: segment.clone(),
                ordinal: self
                    .segments
                    .iter()
                    .find(|meta| &meta.id == segment)
                    .and_then(|meta| skip_index_ordinal(meta, id))
                    .unwrap_or(0),
                seq_no: *seq_no,
            })
    }

    /// Where the newest copy of each of `ids` lives, without the version table.
    ///
    /// Walking the segments newest first and asking each one's `.sidx` settles
    /// which copy answers with one point read per segment per id, so a caller
    /// naming a few hundred documents pays for those and not for the table over
    /// the whole generation - the table builds an entry per live document, and
    /// a save of one file must not pay for the graph.
    ///
    /// A segment without a side-car cannot say whether it holds an id, so a
    /// snapshot holding one is resolved through [`Self::versions`] instead: the
    /// point read is an optimisation over the table, never a second answer.
    #[must_use]
    fn newest_copies(&self, ids: &[&str]) -> HashMap<String, DocLocation> {
        let mut found: HashMap<String, DocLocation> = HashMap::with_capacity(ids.len());
        let mut pending: Vec<&str> = ids.to_vec();
        pending.sort_unstable();
        pending.dedup();
        if self.segments.iter().all(|meta| !meta.sidx_path.is_empty()) {
            for meta in self.segments.iter().rev() {
                if pending.is_empty() {
                    break;
                }
                let mut ordinals: Vec<u32> = pending
                    .iter()
                    .filter_map(|id| skip_index_ordinal(meta, id))
                    .collect();
                if ordinals.is_empty() {
                    continue;
                }
                ordinals.sort_unstable();
                ordinals.dedup();
                let rows = match read_stored_ids(meta, &ordinals) {
                    Ok(rows) => rows,
                    // A damaged identity column answers nothing; the table below
                    // still can, from the same rows.
                    Err(_) => break,
                };
                for (ordinal, id, seq_no) in rows {
                    let Some(position) = pending.iter().position(|wanted| **wanted == id) else {
                        continue;
                    };
                    let id = pending.swap_remove(position);
                    // The first segment that holds the id, walking newest
                    // first, holds its newest copy.
                    if self.is_deleted_at(id, seq_no) {
                        continue;
                    }
                    found.insert(
                        id.to_owned(),
                        DocLocation {
                            segment: meta.id.clone(),
                            ordinal,
                            seq_no,
                        },
                    );
                }
            }
            if pending.is_empty() {
                return found;
            }
        }
        // Segments the side-cars could not settle - a segment without one, or a
        // hash collision they answered with another id's row - come from the
        // version table, and from the scan one segment pays to name an ordinal.
        let versions = self.versions();
        let mut by_segment: HashMap<&SegmentId, Vec<(String, SeqNo)>> = HashMap::new();
        for id in pending {
            let Some((seq_no, segment)) = versions.get(id) else {
                continue;
            };
            if self.is_deleted_at(id, *seq_no) {
                continue;
            }
            by_segment
                .entry(segment)
                .or_default()
                .push((id.to_owned(), *seq_no));
        }
        for (segment, wanted) in by_segment {
            let Some(meta) = self.segments.iter().find(|meta| &meta.id == segment) else {
                continue;
            };
            let wanted_by_id: HashMap<&str, SeqNo> = wanted
                .iter()
                .map(|(id, seq_no)| (id.as_str(), *seq_no))
                .collect();
            for (id, ordinal) in resolve_segment_ordinals(meta, &wanted_by_id).unwrap_or_default() {
                let Some(seq_no) = wanted_by_id.get(id.as_str()).copied() else {
                    continue;
                };
                found.insert(
                    id,
                    DocLocation {
                        segment: segment.clone(),
                        ordinal,
                        seq_no,
                    },
                );
            }
        }
        found
    }

    /// Doc-values columns of one segment, or `None` when the segment carries no
    /// `Columns` section (written before the column store landed).
    pub fn segment_columns(&self, segment: &SegmentId) -> Result<Option<BTreeMap<String, Column>>> {
        self.segment_columns_of(segment, None)
    }

    /// Doc-values columns of one segment, decoding only `wanted` when it is
    /// `Some`.
    ///
    /// Every production caller names the one or two columns it reads, and the
    /// byte bulk of a graph segment's `Columns` section is the `body` column it
    /// never asks for. Skipping the decode of a column nobody named is what
    /// makes a fingerprint pass cost one numeric column instead of every node
    /// and edge body.
    ///
    /// # Errors
    ///
    /// [`StorageError::SegmentNotFound`] for an unknown segment, plus the
    /// side-car framing errors of [`doc_values::decode_columns_projected`].
    pub fn segment_columns_of(
        &self,
        segment: &SegmentId,
        wanted: Option<&BTreeSet<&str>>,
    ) -> Result<Option<BTreeMap<String, Column>>> {
        let Some(meta) = self.segments.iter().find(|meta| &meta.id == segment) else {
            return Err(StorageError::SegmentNotFound(segment.clone()));
        };
        let reader = SegmentReader::open(&meta.seg_path)?;
        let probe = std::env::var_os("CODEL_TIMING").map(|_| std::time::Instant::now());
        match reader.section(SectionType::Columns)? {
            Some(bytes) => {
                let decoded = doc_values::decode_columns_projected(bytes, wanted).map(Some);
                if let Some(start) = probe {
                    eprintln!(
                        "codel-timing:   segment-columns {} docs {} decode {} ms",
                        segment,
                        meta.doc_count,
                        start.elapsed().as_millis()
                    );
                }
                decoded
            }
            None => Ok(None),
        }
    }

    /// Ids of live documents whose numeric `field` lies in the queried range.
    ///
    /// The range is resolved against the opaque stored numbers (integers as
    /// themselves, anything else as `f64` bits), so `3` matches `3.0`. Ids come
    /// back in segment order with duplicates dropped; a copy superseded by a
    /// later write, or hidden by a delete, is not returned.
    pub fn numeric_range_ids(
        &self,
        field: &str,
        min: f64,
        max: f64,
        min_inclusive: bool,
        max_inclusive: bool,
    ) -> Result<Vec<String>> {
        self.column_matches(field, |columns| match columns.get(field) {
            Some(Column::Numeric(column)) => {
                column.range_doc_ids(min, max, min_inclusive, max_inclusive)
            }
            _ => Vec::new(),
        })
    }

    /// Ids of live documents whose keyword `field` equals `term`.
    ///
    /// Same resolution rules as [`ShardSnapshot::numeric_range_ids`]; a field
    /// stored as numbers matches nothing here.
    pub fn keyword_match_ids(&self, field: &str, term: &str) -> Result<Vec<String>> {
        self.column_matches(field, |columns| match columns.get(field) {
            Some(Column::Keyword(column)) => column.doc_ids(term),
            _ => Vec::new(),
        })
    }

    /// `doc_id -> value of numeric `field``, for every live document that
    /// carries one.
    ///
    /// The bulk counterpart of [`ShardSnapshot::numeric_range_ids`]: a writer
    /// that keeps a content fingerprint in a numeric field asks this which ids
    /// the shard already holds a version of, and pays one column decode per
    /// segment instead of one body decode per document. Values come back in the
    /// column's own encoding - the `f64` bit pattern of the number - because
    /// that is what [`doc_values`] stores and answers range queries with.
    pub fn numeric_values(&self, field: &str) -> Result<HashMap<String, i64>> {
        let wanted: BTreeSet<&str> = std::iter::once(field).collect();
        self.live_rows(
            &wanted,
            |columns| match columns.get(field) {
                Some(Column::Numeric(column)) => (0..column.doc_count).collect(),
                _ => Vec::new(),
            },
            |columns, ordinal| match columns.get(field) {
                Some(Column::Numeric(column)) => column.get(ordinal),
                _ => None,
            },
        )
    }

    /// Visit every live document once, with the value numeric `field` holds at
    /// its row.
    ///
    /// The streaming counterpart of [`ShardSnapshot::numeric_values`]: a writer
    /// that compares each stored value against a table it already holds pays the
    /// column decode and one visit per document, where the bulk read costs a
    /// cloned id string and a second hash for every row of the generation.
    /// `None` is a row that holds no value for `field` - a document written
    /// before the column existed, or one a segment carries no columns for - and
    /// is the value a caller that compares by fingerprint reads as "not this
    /// one".
    ///
    /// # Errors
    ///
    /// The side-car and identity errors [`ShardSnapshot::numeric_values`] has.
    pub fn for_each_live_number(
        &self,
        field: &str,
        visit: &mut impl FnMut(&str, Option<i64>),
    ) -> Result<()> {
        self.visit_live(Some(field), visit)
    }

    /// Visit the id of every live document once, decoding no column at all.
    ///
    /// For a writer that has to name the documents a generation no longer holds
    /// - the few a shard holds and a manifest does not count - and so needs the
    /// ids and none of their values.
    ///
    /// # Errors
    ///
    /// The identity errors [`ShardSnapshot::numeric_values`] has.
    pub fn for_each_live_id(&self, visit: &mut impl FnMut(&str)) -> Result<()> {
        self.visit_live(None, &mut |id, _| visit(id))
    }

    /// Visit every live document whose newest copy sits above `since`, with the
    /// value numeric `field` holds at its row.
    ///
    /// The watermarked counterpart of [`ShardSnapshot::for_each_live_number`]:
    /// a writer that holds a record of everything the shard held up to `since`
    /// asks only what moved after it, so a segment whose rows all sit at or
    /// below the watermark is skipped without decoding a column. The
    /// newest-copy rule is the unconditional walk's, so a row this visits is
    /// the copy the shard answers for that id today.
    ///
    /// # Errors
    ///
    /// The side-car and identity errors [`ShardSnapshot::numeric_values`] has.
    pub fn for_each_live_number_after(
        &self,
        field: &str,
        since: SeqNo,
        visit: &mut impl FnMut(&str, Option<i64>),
    ) -> Result<()> {
        self.visit_live_after(Some(field), since, visit)
    }

    /// Visit the id of every live document whose newest copy sits above
    /// `since`, decoding no column at all.
    ///
    /// The watermarked counterpart of [`ShardSnapshot::for_each_live_id`], for
    /// a writer that has to name the documents a shard holds above the
    /// generation it published.
    ///
    /// # Errors
    ///
    /// The identity errors [`ShardSnapshot::numeric_values`] has.
    pub fn for_each_live_id_after(&self, since: SeqNo, visit: &mut impl FnMut(&str)) -> Result<()> {
        self.visit_live_after(None, since, &mut |id, _| visit(id))
    }

    /// `doc_id -> value of numeric `value_field``, for every live document
    /// whose numeric columns `fields` hold one of `terms`.
    ///
    /// The targeted counterpart of [`ShardSnapshot::numeric_values`]: a writer
    /// that has just changed one path asks which documents sit behind it, and
    /// the answer is one column decode per segment - the terms are looked up in
    /// the sorted index each segment keeps, so no body and no whole column is
    /// walked. Several fields may be named because a document can carry a path
    /// in more than one place (the path a node lives in, the path an edge points
    /// at), and one pass answers for all of them.
    ///
    /// Terms and returned values are in the column's own encoding - the `f64`
    /// bit pattern of the number - as in [`ShardSnapshot::numeric_values`].
    pub fn numeric_term_values(
        &self,
        fields: &[&str],
        terms: &[f64],
        value_field: &str,
    ) -> Result<HashMap<String, i64>> {
        let mut out = HashMap::new();
        let wanted: BTreeSet<&str> = fields.iter().copied().chain([value_field]).collect();
        let mut seen: HashSet<String> = HashSet::new();
        for meta in self.segments.iter().rev() {
            let Some(columns) = self.segment_columns_of(&meta.id, Some(&wanted))? else {
                continue;
            };
            let mut ordinals = BTreeSet::new();
            for field in fields {
                let Some(Column::Numeric(column)) = columns.get(*field) else {
                    continue;
                };
                for term in terms {
                    ordinals.extend(column.range_doc_ids(*term, *term, true, true));
                }
            }
            if ordinals.is_empty() {
                continue;
            }
            let Some(Column::Numeric(values)) = columns.get(value_field) else {
                continue;
            };
            let ordinals: Vec<u32> = ordinals.into_iter().collect();
            // Identity only: the bodies are never decoded on this pass.
            for (ordinal, doc_id, seq_no) in read_stored_ids(meta, &ordinals)? {
                if !seen.insert(doc_id.clone()) {
                    continue;
                }
                if self.is_deleted_at(&doc_id, seq_no) {
                    continue;
                }
                if let Some(value) = values.get(ordinal) {
                    out.insert(doc_id, value);
                }
            }
        }
        Ok(out)
    }

    /// The values `fields` hold at the rows of the live documents `ids`.
    ///
    /// Each answer is aligned with `fields` and in the column's own encoding -
    /// the `f64` bit pattern of the number, as in
    /// [`numeric_values`](Self::numeric_values) - with `None` where the row
    /// carries no value for that field, and no answer at all for an id that is
    /// not live. A caller that needs the columns a document was filed under
    /// pays for those columns here instead of the body inflate a point read
    /// costs.
    pub fn numeric_at(
        &self,
        ids: &[&str],
        fields: &[&str],
    ) -> Result<HashMap<String, Vec<Option<i64>>>> {
        let mut out: HashMap<String, Vec<Option<i64>>> = HashMap::with_capacity(ids.len());
        if ids.is_empty() || fields.is_empty() {
            return Ok(out);
        }
        let wanted_fields: BTreeSet<&str> = fields.iter().copied().collect();
        let mut by_segment: HashMap<SegmentId, Vec<(String, u32)>> = HashMap::new();
        for (id, location) in self.newest_copies(ids) {
            by_segment
                .entry(location.segment)
                .or_default()
                .push((id, location.ordinal));
        }
        for (segment_id, wanted) in by_segment {
            let Some(meta) = self.segments.iter().find(|meta| meta.id == segment_id) else {
                return Err(StorageError::SegmentNotFound(segment_id.to_string()));
            };
            let ordinals: HashMap<String, u32> = wanted.into_iter().collect();
            let Some(columns) = self.segment_columns_of(&meta.id, Some(&wanted_fields))? else {
                // A segment written before the columnar codec carries no column
                // at all: every field of every row it holds is `None`.
                for id in ordinals.keys() {
                    out.insert(id.clone(), vec![None; fields.len()]);
                }
                continue;
            };
            for (id, ordinal) in ordinals {
                let values: Vec<Option<i64>> = fields
                    .iter()
                    .map(|field| match columns.get(*field) {
                        Some(Column::Numeric(column)) => column.get(ordinal),
                        _ => None,
                    })
                    .collect();
                out.insert(id, values);
            }
        }
        Ok(out)
    }

    /// Ids of live documents whose numeric `fields` hold one of `terms`.
    ///
    /// The ids-only counterpart of [`ShardSnapshot::numeric_term_values`], for
    /// a writer that has to know which documents sit behind a changed value but
    /// not what they carry. A segment that was written with a term index
    /// answers from that section, which is a few kilobytes, instead of
    /// inflating the column and rebuilding its per-row sorted index; a segment
    /// without one (older, or a column too scattered to index) falls back to
    /// the column decode. Either way the terms are in the column's own encoding
    /// — the `f64` reading of the number — as in
    /// [`ShardSnapshot::numeric_term_values`].
    pub fn numeric_term_ids(&self, fields: &[&str], terms: &[f64]) -> Result<HashSet<String>> {
        let mut out = HashSet::new();
        let mut seen: HashSet<String> = HashSet::new();
        for meta in self.segments.iter().rev() {
            let ordinals = self.term_ordinals(meta, fields, terms)?;
            if ordinals.is_empty() {
                continue;
            }
            // Identity only: the bodies are never decoded on this pass.
            for (_, doc_id, seq_no) in read_stored_ids(meta, &ordinals)? {
                if !seen.insert(doc_id.clone()) {
                    continue;
                }
                if self.is_deleted_at(&doc_id, seq_no) {
                    continue;
                }
                out.insert(doc_id);
            }
        }
        Ok(out)
    }

    /// Segment-local ordinals whose `fields` hold one of `terms`, from the
    /// segment's term index where it has one and from the columns where it does
    /// not.
    fn term_ordinals(
        &self,
        meta: &SegmentMeta,
        fields: &[&str],
        terms: &[f64],
    ) -> Result<Vec<u32>> {
        let reader = SegmentReader::open(&meta.seg_path)?;
        // A damaged index is worth exactly what a missing one is: the column
        // still answers, so a lookup never turns a readable segment into a
        // failed save.
        let index = match reader.section(SectionType::TermIndex)? {
            Some(bytes) => TermIndex::decode(bytes).ok(),
            None => None,
        };
        let mut ordinals = BTreeSet::new();
        let mut missing: Vec<&str> = Vec::new();
        for field in fields {
            match index.as_ref().and_then(|index| index.field(field)) {
                Some(terms_of_field) => {
                    for term in terms {
                        ordinals.extend(terms_of_field.doc_ids(term.to_bits() as i64));
                    }
                }
                None => missing.push(field),
            }
        }
        if !missing.is_empty() {
            let wanted: BTreeSet<&str> = missing.iter().copied().collect();
            if let Some(columns) = self.segment_columns_of(&meta.id, Some(&wanted))? {
                for field in missing {
                    let Some(Column::Numeric(column)) = columns.get(field) else {
                        continue;
                    };
                    for term in terms {
                        ordinals.extend(column.range_doc_ids(*term, *term, true, true));
                    }
                }
            }
        }
        Ok(ordinals.into_iter().collect())
    }

    /// Walk the live documents newest segment first, exactly once each, with the
    /// value numeric `field` holds at that row.
    ///
    /// [`live_rows`](Self::live_rows) resolves the same rows into a map keyed by
    /// document id; this hands each one to the caller instead, so a caller that
    /// keeps its own table - keyed by its own hash of the id - or that only
    /// collects the few documents a generation dropped pays no per-row map entry
    /// and no cloned id string.
    fn visit_live(
        &self,
        field: Option<&str>,
        visit: &mut impl FnMut(&str, Option<i64>),
    ) -> Result<()> {
        let wanted: BTreeSet<&str> = field.into_iter().collect();
        // The id hashes the engine already sorts rows by: a document id is 40
        // bytes of path, and hashing it once per row beats the two string hashes
        // a `HashSet<String>` pays to file it and to ask whether a copy is
        // already resolved.
        let mut seen: rustc_hash::FxHashSet<u64> = rustc_hash::FxHashSet::default();
        for meta in self.segments.iter().rev() {
            let columns = match field {
                Some(_) => self.segment_columns_of(&meta.id, Some(&wanted))?,
                None => None,
            };
            let rows = u32::try_from(meta.doc_count).unwrap_or(u32::MAX);
            let ordinals: Vec<u32> = (0..rows).collect();
            // Identity only: the bodies are never decoded on this pass.
            for (ordinal, doc_id, seq_no) in read_stored_ids(meta, &ordinals)? {
                if !seen.insert(id_hash(doc_id.as_bytes())) {
                    continue;
                }
                if self.is_deleted_at(&doc_id, seq_no) {
                    continue;
                }
                let value = field.and_then(|field| {
                    match columns.as_ref().and_then(|columns| columns.get(field)) {
                        Some(Column::Numeric(column)) => column.get(ordinal),
                        _ => None,
                    }
                });
                visit(&doc_id, value);
            }
        }
        Ok(())
    }

    /// The watermarked form of [`ShardSnapshot::visit_live`]: same resolution,
    /// same order, but a segment whose newest row is at or below `since` holds
    /// nothing the caller has not seen, so it is skipped without a column
    /// decode.
    fn visit_live_after(
        &self,
        field: Option<&str>,
        since: SeqNo,
        visit: &mut impl FnMut(&str, Option<i64>),
    ) -> Result<()> {
        let wanted: BTreeSet<&str> = field.into_iter().collect();
        let mut seen: rustc_hash::FxHashSet<u64> = rustc_hash::FxHashSet::default();
        for meta in self.segments.iter().rev() {
            if meta.max_seq_no <= since {
                continue;
            }
            let columns = match field {
                Some(_) => self.segment_columns_of(&meta.id, Some(&wanted))?,
                None => None,
            };
            let rows = u32::try_from(meta.doc_count).unwrap_or(u32::MAX);
            let ordinals: Vec<u32> = (0..rows).collect();
            // Identity only: the bodies are never decoded on this pass.
            for (ordinal, doc_id, seq_no) in read_stored_ids(meta, &ordinals)? {
                // Marked before the watermark check: the newest copy of an id
                // is the one the shard answers for, and one at or below the
                // watermark is not this pass's business, but it still hides
                // every older copy of the same id.
                if !seen.insert(id_hash(doc_id.as_bytes())) {
                    continue;
                }
                if seq_no <= since {
                    continue;
                }
                if self.is_deleted_at(&doc_id, seq_no) {
                    continue;
                }
                let value = field.and_then(|field| {
                    match columns.as_ref().and_then(|columns| columns.get(field)) {
                        Some(Column::Numeric(column)) => column.get(ordinal),
                        _ => None,
                    }
                });
                visit(&doc_id, value);
            }
        }
        Ok(())
    }

    /// Resolve the rows `select` picks to the live documents behind them.
    ///
    /// Segments are walked newest first, so the first row that names an id is
    /// that id's newest copy and a superseded one is skipped without building
    /// the version table over the whole generation - which is what a writer
    /// paying for one changed file must not do. A copy hidden by a newer delete
    /// hides the older copies with it, because a delete is compared against the
    /// newest copy, so a marked id never comes back from an older segment.
    fn live_rows<T, S, V>(
        &self,
        wanted: &BTreeSet<&str>,
        mut select: S,
        mut value: V,
    ) -> Result<HashMap<String, T>>
    where
        S: FnMut(&BTreeMap<String, Column>) -> Vec<u32>,
        V: FnMut(&BTreeMap<String, Column>, u32) -> Option<T>,
    {
        let mut out = HashMap::new();
        let mut seen: HashSet<String> = HashSet::new();
        for meta in self.segments.iter().rev() {
            let Some(columns) = self.segment_columns_of(&meta.id, Some(wanted))? else {
                continue;
            };
            let mut matched = select(&columns);
            if matched.is_empty() {
                continue;
            }
            matched.sort_unstable();
            matched.dedup();
            // Identity only: the bodies are never decoded on this pass.
            for (ordinal, doc_id, seq_no) in read_stored_ids(meta, &matched)? {
                if !seen.insert(doc_id.clone()) {
                    continue;
                }
                if self.is_deleted_at(&doc_id, seq_no) {
                    continue;
                }
                if let Some(payload) = value(&columns, ordinal) {
                    out.insert(doc_id, payload);
                }
            }
        }
        Ok(out)
    }

    fn column_matches<F>(&self, field: &str, rows: F) -> Result<Vec<String>>
    where
        F: Fn(&BTreeMap<String, Column>) -> Vec<u32>,
    {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        let wanted: BTreeSet<&str> = std::iter::once(field).collect();
        for meta in &self.segments {
            let Some(columns) = self.segment_columns_of(&meta.id, Some(&wanted))? else {
                continue;
            };
            if !columns.contains_key(field) {
                continue;
            }
            let mut matched = rows(&columns);
            if matched.is_empty() {
                continue;
            }
            matched.sort_unstable();
            matched.dedup();
            // Segment-local ordinal → doc id, then filter to the copy this
            // snapshot still resolves. Only the matched rows are hydrated, and
            // only their identity: the bodies are never decoded on a filter.
            for (_, doc_id, seq_no) in read_stored_ids(meta, &matched)? {
                let live = self
                    .versions()
                    .get(&doc_id)
                    .is_some_and(|(known, _)| *known == seq_no)
                    && !self.is_deleted(&doc_id);
                if live && seen.insert(doc_id.clone()) {
                    out.push(doc_id);
                }
            }
        }
        Ok(out)
    }
}

fn build_versions(segments: &[Arc<SegmentMeta>]) -> VersionTable {
    let mut versions = VersionTable::new();
    // Oldest first, so a later copy of the same id overwrites the record and
    // the newest sequence number wins. A sequence comparison is still applied
    // because merge output can be listed after its inputs within one publish.
    for segment in segments {
        // Identity and sequence numbers only: this runs on every open and every
        // publish, and the bodies are not part of the version table.
        let ordinals: Vec<u32> = (0..segment.doc_count.min(u32::MAX as u64) as u32).collect();
        let Ok(rows) = read_stored_ids(segment, &ordinals) else {
            continue;
        };
        for (_, id, seq_no) in rows {
            match versions.get(&id) {
                Some((known_seq, _)) if *known_seq >= seq_no => {}
                _ => {
                    versions.insert(id, (seq_no, segment.id.clone()));
                }
            }
        }
    }
    versions
}

fn read_stored(segment: &SegmentMeta) -> Result<Vec<StoredDoc>> {
    let path = PathBuf::from(&segment.seg_path);
    let reader = SegmentReader::open(&path)?;
    let Some(bytes) = reader.section(SectionType::Stored)? else {
        return Ok(Vec::new());
    };
    // A columnar frame can hand back every row without first rewriting itself
    // into one JSON array of all documents, and its rows are independent, so
    // the hydration runs on the pool. The generic path below materialises the
    // whole array as text and parses it on one thread, which is what made
    // loading a large graph take tens of seconds.
    if is_stored_frame(bytes) {
        let ordinals: Vec<usize> = segment_ordinals(segment)
            .into_iter()
            .map(|ordinal| ordinal as usize)
            .collect();
        if let Ok(stored_codec::StoredV2RowHydrationResult::Hydrated { rows, .. }) =
            stored_codec::decode_stored_v2_rows_projected_parallel(bytes, &ordinals, None)
            && rows.len() == ordinals.len()
        {
            let docs: Vec<StoredDoc> = rows
                .into_iter()
                .map(stored_doc_from_row_hydrated)
                .collect::<Result<Vec<_>>>()?;
            return Ok(docs);
        }
    }
    decode_stored(bytes)
}

/// Record why a segment could not serve the typed read, and answer that it did
/// not.
///
/// A load that falls back decodes the segment twice, so the segment that
/// declined and the reason are worth naming: `CODEL_TIMING=1` prints them.
fn typed_declined<T>(segment: &SegmentMeta, reason: &str) -> Option<Vec<StoredTypedDoc<T>>> {
    if std::env::var_os("CODEL_TIMING").is_some() {
        eprintln!(
            "codel-timing: typed read declined for segment {} ({} docs): {reason}",
            segment.id, segment.doc_count
        );
    }
    None
}

/// One segment's rows with its body column decoded straight into typed values.
///
/// The envelope's other top-level fields are hydrated as usual and the body
/// column is parsed once into the caller's row type, so no `serde_json::Value`
/// is ever built for a body. `None` means this segment cannot serve that read
/// and the caller must fall back to [`read_stored`].
fn read_stored_typed<T, F>(
    segment: &SegmentMeta,
    body_column: &str,
    fields: &[&str],
    decode: &F,
) -> Result<Option<Vec<StoredTypedDoc<T>>>>
where
    T: Send,
    F: Fn(&str, &str) -> std::result::Result<T, StorageError> + Sync,
{
    let path = PathBuf::from(&segment.seg_path);
    let reader = SegmentReader::open(&path)?;
    let Some(bytes) = reader.section(SectionType::Stored)? else {
        return Ok(typed_declined(segment, "no stored section"));
    };
    if !is_stored_frame(bytes) {
        return Ok(typed_declined(
            segment,
            "stored section is not a columnar frame",
        ));
    }
    let ordinals: Vec<usize> = segment_ordinals(segment)
        .into_iter()
        .map(|ordinal| ordinal as usize)
        .collect();
    let stored_codec::StoredV2RowHydrationResult::Hydrated { rows, .. } =
        stored_codec::decode_stored_v2_rows_projected_parallel(bytes, &ordinals, Some(fields))?
    else {
        return Ok(typed_declined(
            segment,
            "envelope columns are not readable row by row",
        ));
    };
    if rows.len() != ordinals.len() {
        return Ok(typed_declined(
            segment,
            "envelope hydration returned a different row count",
        ));
    }
    // The hydrate sorts the ordinals it is given and answers one row per
    // ordinal, so row `position` is the id of the body at that position.
    let ids: Vec<Option<&str>> = rows.iter().map(|row| row.id.as_str()).collect();
    let bodies = stored_codec::decode_stored_v2_column_typed(
        bytes,
        &ordinals,
        body_column,
        |position, raw| {
            let Some(id) = ids.get(position).copied().flatten() else {
                return Err(StorageError::CorruptSection {
                    section: "Stored",
                    reason: format!("stored row {position} has a non-string _id"),
                });
            };
            decode(id, raw)
        },
    )?;
    let Some(bodies) = bodies else {
        return Ok(typed_declined(
            segment,
            "body column is not readable row by row",
        ));
    };
    let mut documents = Vec::with_capacity(rows.len());
    for (row, body) in rows.into_iter().zip(bodies) {
        let stored_codec::StoredV2HydratedRow {
            ordinal,
            id,
            seq_no,
            source,
        } = row;
        let id = id
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| StorageError::CorruptSection {
                section: "Stored",
                reason: format!("stored row {ordinal} has a non-string _id"),
            })?;
        let seq_no = seq_no
            .as_u64()
            .ok_or_else(|| StorageError::CorruptSection {
                section: "Stored",
                reason: format!("stored row {id} has no _seq_no"),
            })?;
        documents.push(StoredTypedDoc {
            id,
            fields: Value::Object(source),
            body,
            seq_no,
        });
    }
    Ok(Some(documents))
}

/// One hydrated columnar row as a [`StoredDoc`].
fn stored_doc_from_row_hydrated(row: stored_codec::StoredV2HydratedRow) -> Result<StoredDoc> {
    let stored_codec::StoredV2HydratedRow {
        ordinal,
        id,
        seq_no,
        source,
    } = row;
    let id = id
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| StorageError::CorruptSection {
            section: "Stored",
            reason: format!("stored row {ordinal} has a non-string _id"),
        })?;
    let seq_no = seq_no
        .as_u64()
        .ok_or_else(|| StorageError::CorruptSection {
            section: "Stored",
            reason: format!("stored row {id} has no _seq_no"),
        })?;
    Ok(StoredDoc::new(id, Value::Object(source), seq_no))
}

/// Segment-local ordinals a segment's `Stored` section is expected to hold.
fn segment_ordinals(segment: &SegmentMeta) -> Vec<u32> {
    (0..segment.doc_count.min(u32::MAX as u64) as u32).collect()
}

/// Segment-local ordinal of `id`, from the segment's `.sidx` side-car.
///
/// The side-car is a sorted table of `(id hash, ordinal)` records, so this
/// binary-searches the file itself: a read of about twenty 12-byte records,
/// where decoding the id table it replaced meant parsing every entry (63 MB
/// and hundreds of milliseconds on a half-million-doc segment) to answer the
/// same question. The row it lands on is still compared with `id` by the
/// caller, so a hash collision costs a scan, never a wrong answer.
///
/// `None` when the segment has no side-car, one written by an older build, or
/// one that is unreadable: every one of those costs the scan it was added to
/// remove, and none of them may fail a read the scan could answer.
fn skip_index_ordinal(segment: &SegmentMeta, id: &str) -> Option<u32> {
    if segment.sidx_path.is_empty() {
        return None;
    }
    StoredSkipIndex::lookup_in_path(&segment.sidx_path, id)
}

/// One row of a segment, hydrating only that row.
///
/// Used for a point read once the version table resolved which row to answer
/// with; the rest of the segment's bodies stay encoded.
fn read_stored_row(segment: &SegmentMeta, ordinal: u32) -> Result<Option<StoredDoc>> {
    let path = PathBuf::from(&segment.seg_path);
    let reader = SegmentReader::open(&path)?;
    let Some(bytes) = reader.section(SectionType::Stored)? else {
        return Ok(None);
    };
    if is_stored_frame(bytes) {
        let wanted = [ordinal as usize];
        if let Ok(stored_codec::StoredV2RowHydrationResult::Hydrated { rows, .. }) =
            stored_codec::decode_stored_v2_rows(bytes, &wanted)
            && let Some(row) = rows.into_iter().next()
        {
            return stored_doc_from_row_hydrated(row).map(Some);
        }
    }
    Ok(decode_stored(bytes)?.into_iter().nth(ordinal as usize))
}

/// Hydrate the rows `wanted` names - `(id, seq_no)` pairs' newest copies - into
/// `out`, with one decode of the segment's stored section.
///
/// A row the `.sidx` side-car points at is taken as a hint and verified: an id
/// or sequence number that disagrees with the copy the version table resolved
/// is re-resolved with one pass over the identity columns, the same price a
/// single point read pays for a segment without a side-car.
fn hydrate_segment_rows(
    segment: &SegmentMeta,
    wanted: &[(String, SeqNo)],
    out: &mut HashMap<String, StoredDoc>,
) -> Result<()> {
    let path = PathBuf::from(&segment.seg_path);
    let reader = SegmentReader::open(&path)?;
    let Some(bytes) = reader.section(SectionType::Stored)? else {
        return Ok(());
    };
    let by_id: HashMap<&str, SeqNo> = wanted
        .iter()
        .map(|(id, seq_no)| (id.as_str(), *seq_no))
        .collect();
    let ordinals: Vec<u32> = resolve_segment_ordinals(segment, &by_id)?
        .into_values()
        .collect();
    hydrate_rows_at(bytes, &ordinals, &by_id, out)
}

/// `id -> segment-local ordinal` for the ids `wanted` names, each of which has
/// its newest copy in `segment`.
///
/// The `.sidx` side-car names the row directly. An id it does not name - a
/// segment without one, or a hint that points at another row - is resolved with
/// one pass over the segment's identity columns, which is the price a point read
/// pays for such a segment anyway. A copy whose sequence number is not the one
/// the version table resolved is not that id's row and is left out.
fn resolve_segment_ordinals(
    segment: &SegmentMeta,
    wanted: &HashMap<&str, SeqNo>,
) -> Result<HashMap<String, u32>> {
    let mut resolved: HashMap<String, u32> = HashMap::with_capacity(wanted.len());
    let mut candidates: Vec<u32> = Vec::with_capacity(wanted.len());
    for id in wanted.keys() {
        if let Some(ordinal) = skip_index_ordinal(segment, id) {
            candidates.push(ordinal);
        }
    }
    candidates.sort_unstable();
    candidates.dedup();
    if !candidates.is_empty() {
        for (ordinal, row_id, row_seq) in read_stored_ids(segment, &candidates)? {
            if wanted.get(row_id.as_str()) == Some(&row_seq) {
                resolved.entry(row_id).or_insert(ordinal);
            }
        }
    }
    if resolved.len() == wanted.len() {
        return Ok(resolved);
    }
    for (ordinal, row_id, row_seq) in read_stored_ids(segment, &segment_ordinals(segment))? {
        if resolved.contains_key(&row_id) || wanted.get(row_id.as_str()) != Some(&row_seq) {
            continue;
        }
        resolved.insert(row_id, ordinal);
    }
    Ok(resolved)
}

/// Hydrate the stored rows at `ordinals` into `out`, keeping a row only when it
/// is the copy `by_id` names and that copy is not already hydrated.
fn hydrate_rows_at(
    bytes: &[u8],
    ordinals: &[u32],
    by_id: &HashMap<&str, SeqNo>,
    out: &mut HashMap<String, StoredDoc>,
) -> Result<()> {
    if ordinals.is_empty() {
        return Ok(());
    }
    if is_stored_frame(bytes) {
        let wanted: Vec<usize> = ordinals.iter().map(|ordinal| *ordinal as usize).collect();
        if let Ok(stored_codec::StoredV2RowHydrationResult::Hydrated { rows, .. }) =
            stored_codec::decode_stored_v2_rows(bytes, &wanted)
        {
            for row in rows {
                let doc = stored_doc_from_row_hydrated(row)?;
                keep_if_wanted(doc, by_id, out);
            }
            return Ok(());
        }
    }
    // A segment written before the columnar codec has no rows to hydrate
    // selectively, so it is decoded whole.
    for doc in decode_stored(bytes)? {
        keep_if_wanted(doc, by_id, out);
    }
    Ok(())
}

/// Insert `doc` when it is the copy `by_id` names and nothing hydrated it yet.
fn keep_if_wanted(
    doc: StoredDoc,
    by_id: &HashMap<&str, SeqNo>,
    out: &mut HashMap<String, StoredDoc>,
) {
    if by_id.get(doc.id.as_str()) == Some(&doc.seq_no) {
        out.entry(doc.id.clone()).or_insert(doc);
    }
}

/// `(ordinal, id, seq_no)` for the requested segment-local ordinals.
///
/// A filter answers in terms of identity and sequence numbers, so a canonical
/// stored frame is hydrated row-selectively (`zbs` columns) instead of decoding
/// every body: `source_fields` is empty, which asks for the identity columns
/// alone. A segment written before the columnar codec has no column directory
/// and is decoded whole. Ordinals past the end of the section are dropped, so a
/// stale row count can never fail a query.
/// 64-bit FNV-1a of a document id.
///
/// Sorting rows by this hash brings the copies of one id together, which is
/// how a merge finds the newest copy without a map over every id.
#[inline]
fn id_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn read_stored_ids(segment: &SegmentMeta, ordinals: &[u32]) -> Result<Vec<(u32, String, SeqNo)>> {
    if ordinals.is_empty() {
        return Ok(Vec::new());
    }
    let path = PathBuf::from(&segment.seg_path);
    let reader = SegmentReader::open(&path)?;
    let mut asked: Vec<usize> = ordinals.iter().map(|&ordinal| ordinal as usize).collect();
    asked.sort_unstable();
    asked.dedup();
    // Identity alone, when the segment carries it: a few hundred kilobytes of
    // inflate and no body parsed, whatever the segment's documents hold.
    if let Some(bytes) = reader.section(SectionType::Identity)?
        && let Some((ids, seqs)) = decode_identity_at(bytes, &asked)
    {
        return Ok(asked
            .into_iter()
            .zip(ids)
            .zip(seqs)
            .map(|((ordinal, id), seq_no)| (ordinal.min(u32::MAX as usize) as u32, id, seq_no))
            .collect());
    }
    let Some(bytes) = reader.section(SectionType::Stored)? else {
        return Ok(Vec::new());
    };
    let corrupt = |reason: String| StorageError::CorruptSection {
        section: "Stored",
        reason,
    };
    let whole = || -> Result<Vec<(u32, String, SeqNo)>> {
        let docs = decode_stored(bytes)?;
        Ok(ordinals
            .iter()
            .filter_map(|&ordinal| {
                let doc = docs.get(ordinal as usize)?;
                Some((ordinal, doc.id.clone(), doc.seq_no))
            })
            .collect())
    };
    if !is_stored_frame(bytes) {
        return whole();
    }
    let wanted = asked;
    // Identity alone, column by column: each identity column is inflated and
    // scanned once and only the rows asked for are parsed, so resolving a few
    // hundred ordinals costs a scan of half a million ids instead of a parse of
    // them. The generic hydration below stays the fallback - it is the selective
    // path for the codecs this one does not read row by row, and the authority
    // on a frame that cannot be read at all.
    if let Some((ids, seqs)) = decode_identity_rows(bytes, &wanted) {
        return Ok(wanted
            .into_iter()
            .zip(ids)
            .zip(seqs)
            .map(|((ordinal, id), seq_no)| (ordinal.min(u32::MAX as usize) as u32, id, seq_no))
            .collect());
    }
    let rows = match stored_codec::decode_stored_v2_rows_projected(bytes, &wanted, &[]) {
        Ok(stored_codec::StoredV2RowHydrationResult::Hydrated { rows, .. }) => rows,
        // A dependency shape this decoder cannot hydrate selectively, or a
        // column table naming a row the frame does not hold: decode the frame
        // whole rather than answer a filter with an error or with nothing.
        Ok(_) | Err(_) => return whole(),
    };
    rows.into_iter()
        .map(|row| {
            let id = row
                .id
                .as_str()
                .ok_or_else(|| corrupt(format!("stored row {} has a non-string _id", row.ordinal)))?
                .to_owned();
            let seq_no = row
                .seq_no
                .as_u64()
                .ok_or_else(|| corrupt(format!("stored row {id} has no _seq_no")))?;
            Ok((row.ordinal.min(u32::MAX as usize) as u32, id, seq_no))
        })
        .collect()
}

/// `(id, seq_no)` for each of `wanted`, from the identity columns alone.
///
/// `wanted` must be sorted and deduplicated, and the values come back in that
/// order. `None` means the frame is not columnar, holds no identity column, or
/// holds one in a codec that is not read row by row - a dictionary, a typed
/// integer - or names a row the frame does not hold. Every one of those is left
/// to the generic hydration, which is selective for exactly those codecs and is
/// the one place a defect in the frame is reported.
fn decode_identity_rows(bytes: &[u8], wanted: &[usize]) -> Option<(Vec<String>, Vec<SeqNo>)> {
    let corrupt = |reason: String| StorageError::CorruptSection {
        section: "Stored",
        reason,
    };
    let ids = stored_codec::decode_stored_v2_column_typed::<String, _>(
        bytes,
        wanted,
        "__id",
        |_, raw| {
            serde_json::from_str(raw)
                .map_err(|error| corrupt(format!("stored row has a non-string _id: {error}")))
        },
    )
    .ok()??;
    let seqs = stored_codec::decode_stored_v2_column_typed::<SeqNo, _>(
        bytes,
        wanted,
        "__seq_no",
        |_, raw| {
            serde_json::from_str(raw)
                .map_err(|error| corrupt(format!("stored row has no _seq_no: {error}")))
        },
    )
    .ok()??;
    Some((ids, seqs))
}

// ── Manifest ─────────────────────────────────────────────────────────────────

/// On-disk shard manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Manifest {
    format_version: u16,
    generation: u64,
    max_seq_no: SeqNo,
    segments: Vec<SegmentMeta>,
}

// ── Shard ────────────────────────────────────────────────────────────────────

/// Configuration for a shard.
#[derive(Debug, Clone)]
pub struct ShardConfig {
    /// Number of segments that must accumulate before a delete or an update
    /// counts as reclaimable by the merge policy.
    pub merge_policy: SizeTieredMergePolicy,
    /// Refuse to open a shard whose manifest records a newer format version.
    pub refuse_newer_format: bool,
}

impl Default for ShardConfig {
    fn default() -> Self {
        Self {
            merge_policy: SizeTieredMergePolicy::default(),
            refuse_newer_format: true,
        }
    }
}

struct ShardState {
    snapshot: Arc<ShardSnapshot>,
    next_seq_no: SeqNo,
}

/// A shard: segments on disk plus the snapshot readers hold.
///
/// One writer at a time (the write lock serializes appends), many readers. The
/// lock is never held across a query: a reader clones the snapshot `Arc` and
/// releases it.
pub struct Shard {
    dir: PathBuf,
    config: ShardConfig,
    state: RwLock<ShardState>,
}

impl std::fmt::Debug for Shard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let generation = self.snapshot().generation;
        f.debug_struct("Shard")
            .field("dir", &self.dir)
            .field("generation", &generation)
            .finish_non_exhaustive()
    }
}

impl Shard {
    /// Open (creating when absent) the shard rooted at `dir`.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(dir, ShardConfig::default())
    }

    /// Open (creating when absent) the shard rooted at `dir` with `config`.
    pub fn open_with(dir: impl AsRef<Path>, config: ShardConfig) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        let manifest_path = dir.join(MANIFEST_FILE);
        let (segments, generation, max_seq_no) = match std::fs::read(&manifest_path) {
            Ok(bytes) => {
                let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|error| {
                    // A manifest that cannot be read must not be treated as
                    // "no segments": that turns every segment on disk into
                    // an orphan that the next GC deletes.
                    StorageError::IncompatibleDataDir(format!(
                        "{} could not be parsed: {error}",
                        manifest_path.display()
                    ))
                })?;
                if manifest.format_version > MANIFEST_FORMAT_VERSION && config.refuse_newer_format {
                    return Err(StorageError::UnsupportedVersion(manifest.format_version));
                }
                (manifest.segments, manifest.generation, manifest.max_seq_no)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // First open of a directory: recover any segment files a crashed
                // flush left behind, so a crash before the first manifest does
                // not lose data that is already durable on disk.
                let recovered = discover_segments(&dir)?;
                let max_seq = recovered
                    .iter()
                    .map(|meta| meta.max_seq_no)
                    .max()
                    .unwrap_or(0);
                (recovered, 0, max_seq)
            }
            Err(error) => return Err(error.into()),
        };

        // A segment file the manifest lists but the directory no longer holds
        // cannot be read, and refusing to open the shard would leave the store
        // permanently unusable: every later save would fail on the same missing
        // file. The listed documents are gone either way, so the generation is
        // dropped here and the load that follows reports the missing documents
        // instead of the missing file.
        let segments = rebase_segments(&dir, segments)?;
        let (segments, missing): (Vec<SegmentMeta>, Vec<SegmentMeta>) = segments
            .into_iter()
            .partition(|meta| Path::new(&meta.seg_path).is_file());
        if !missing.is_empty() {
            eprintln!(
                "codel: graph shard {} lost {} segment file(s); the stored generation is incomplete",
                dir.display(),
                missing.len()
            );
        }
        let segments: Vec<Arc<SegmentMeta>> = segments.into_iter().map(Arc::new).collect();
        let deletes = load_deletes(&segments)?;
        let snapshot = Arc::new(ShardSnapshot {
            generation,
            max_seq_no,
            segments,
            deletes: Arc::new(deletes),
            versions: OnceLock::new(),
        });
        Ok(Self {
            dir,
            config,
            state: RwLock::new(ShardState {
                snapshot,
                next_seq_no: max_seq_no + 1,
            }),
        })
    }

    /// Directory this shard lives in.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Current snapshot. The `Arc` keeps it alive for as long as the caller holds
    /// it, even across concurrent writes.
    #[must_use]
    pub fn snapshot(&self) -> Arc<ShardSnapshot> {
        match self.state.read() {
            Ok(state) => Arc::clone(&state.snapshot),
            Err(poisoned) => Arc::clone(&poisoned.into_inner().snapshot),
        }
    }

    /// Append `docs` as one new segment and publish it.
    ///
    /// Each document takes the next sequence number, so an append of an id that
    /// already exists supersedes the older copy: [`ShardSnapshot::doc`] returns
    /// the new body and [`Shard::merge`] is free to drop the old one. Returns the
    /// snapshot the write published.
    pub fn append(&self, docs: Vec<(String, Value)>) -> Result<Arc<ShardSnapshot>> {
        self.commit(docs, Vec::new())
    }

    /// Append `docs` and tombstone `deletes` as **one** durable commit.
    ///
    /// A commit is one segment and one manifest publication, so the whole change
    /// becomes durable at a single `fsync` boundary: a crash before it lands
    /// leaves neither the documents nor their tombstones, and a reader never sees
    /// one without the other. The writer stage that needs both - a graph save
    /// that both drops and writes documents, then records a manifest naming the
    /// result - would otherwise pay one manifest `fsync` per call.
    ///
    /// The tombstone section is written before the documents and takes the lower
    /// sequence numbers, so a document whose id is also tombstoned in the same
    /// commit (a caller is not prevented from doing that) resolves to the copy
    /// this commit wrote. Returns the snapshot the commit published.
    pub fn commit(
        &self,
        docs: Vec<(String, Value)>,
        deletes: Vec<String>,
    ) -> Result<Arc<ShardSnapshot>> {
        let mut state = self.write_state();
        if docs.is_empty() && deletes.is_empty() {
            return Ok(Arc::clone(&state.snapshot));
        }
        let mut min_seq = state.next_seq_no;
        let mut max_seq = state.next_seq_no;
        let mut pairs: Vec<(SeqNo, String)> = Vec::with_capacity(deletes.len());
        for id in deletes {
            let seq_no = state.next_seq_no;
            state.next_seq_no += 1;
            pairs.push((seq_no, id));
            min_seq = min_seq.min(seq_no);
            max_seq = seq_no;
        }
        let mut stored = Vec::with_capacity(docs.len());
        for (id, source) in docs {
            let seq_no = state.next_seq_no;
            state.next_seq_no += 1;
            stored.push(StoredDoc::new(id, source, seq_no));
            min_seq = min_seq.min(seq_no);
            max_seq = seq_no;
        }

        let mut writer = SegmentWriter::new(&self.dir, SHARD_SCHEMA_VERSION, 0, 0)?;
        if !pairs.is_empty() {
            let borrowed: Vec<(u64, &str)> = pairs
                .iter()
                .map(|(seq_no, id)| (*seq_no, id.as_str()))
                .collect();
            writer.add_section(SectionType::Tombstones, encode_tombstones_v2(&borrowed))?;
        }
        if !stored.is_empty() {
            write_docs(&mut writer, &stored)?;
        }
        let finish = std::time::Instant::now();
        let meta = writer.finish(stored.len() as u64, min_seq, max_seq)?;
        let meta = rebase_segment(&self.dir, meta)?;
        if std::env::var_os("CODEL_TIMING").is_some() {
            eprintln!(
                "codel-timing: shard-finish {} ms",
                finish.elapsed().as_millis()
            );
        }

        let deletes = if pairs.is_empty() {
            Arc::clone(&state.snapshot.deletes)
        } else {
            let mut table = (*state.snapshot.deletes).clone();
            for (seq_no, id) in pairs {
                // Max-seq-wins, so a later delete overwrites an earlier one and
                // an older delete never resurrects a document.
                let entry = table.entry(id).or_insert(seq_no);
                *entry = (*entry).max(seq_no);
            }
            Arc::new(table)
        };
        let mut segments = state.snapshot.segments.clone();
        segments.push(Arc::new(meta));
        self.publish(&mut state, segments, deletes)
    }

    /// Delete `ids`, durably.
    ///
    /// Deletes are written as their own tombstone-only segment, so they survive
    /// a restart without any replay log: reopening a shard unions every
    /// tombstone section into the snapshot's delete set.
    pub fn delete(&self, ids: Vec<String>) -> Result<Arc<ShardSnapshot>> {
        self.commit(Vec::new(), ids)
    }

    /// Rewrite the snapshot from the shard directory.
    ///
    /// Recovery is `open`; this exists for a long-lived process that wants to
    /// pick up a manifest another process wrote. The single-writer contract is
    /// unchanged: two writers on one shard directory are not supported.
    pub fn refresh(&self) -> Result<Arc<ShardSnapshot>> {
        let mut state = self.write_state();
        let manifest_path = self.dir.join(MANIFEST_FILE);
        let bytes = std::fs::read(&manifest_path)?;
        let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|error| {
            StorageError::IncompatibleDataDir(format!(
                "{} could not be parsed: {error}",
                manifest_path.display()
            ))
        })?;
        let segments: Vec<Arc<SegmentMeta>> = rebase_segments(&self.dir, manifest.segments)?
            .into_iter()
            .map(Arc::new)
            .collect();
        let deletes = Arc::new(load_deletes(&segments)?);
        let snapshot = Arc::new(ShardSnapshot {
            generation: manifest.generation,
            max_seq_no: manifest.max_seq_no,
            segments,
            deletes,
            versions: OnceLock::new(),
        });
        state.next_seq_no = state.next_seq_no.max(manifest.max_seq_no + 1);
        state.snapshot = Arc::clone(&snapshot);
        Ok(snapshot)
    }

    /// Merge one group of segments into a single segment.
    ///
    /// The output holds only live documents: tombstoned ids are dropped, and of
    /// several copies of one id only the newest survives. The new segment is
    /// published before the inputs are unlinked, so a crash between the two
    /// leaves extra files (collected by [`Shard::gc_orphans`]) rather than a
    /// missing document.
    pub fn merge(&self, segment_ids: &[SegmentId]) -> Result<Arc<ShardSnapshot>> {
        if segment_ids.len() < 2 {
            return Err(StorageError::MergeAborted(
                "need at least 2 segments to merge".into(),
            ));
        }
        let probe = std::env::var_os("CODEL_TIMING").map(|_| std::time::Instant::now());
        let mut state = self.write_state();
        let inputs: Vec<Arc<SegmentMeta>> = state
            .snapshot
            .segments
            .iter()
            .filter(|meta| segment_ids.iter().any(|id| id == &meta.id))
            .cloned()
            .collect();
        if inputs.len() < 2 {
            return Err(StorageError::MergeAborted(
                "fewer than 2 of the given segments are live".into(),
            ));
        }

        // Newest copy per id among the inputs, then drop deletes.
        let mut newest: BTreeMap<String, StoredDoc> = BTreeMap::new();
        for segment in &inputs {
            for doc in read_stored(segment)? {
                match newest.get(&doc.id) {
                    Some(current) if current.seq_no >= doc.seq_no => {}
                    _ => {
                        newest.insert(doc.id.clone(), doc);
                    }
                }
            }
        }
        let live: Vec<StoredDoc> = newest
            .into_values()
            .filter(|doc| {
                state
                    .snapshot
                    .deletes
                    .get(&doc.id)
                    .is_none_or(|delete_seq| *delete_seq < doc.seq_no)
            })
            .collect();

        if let Some(start) = probe {
            eprintln!(
                "codel-timing:   merge-inputs {} ms",
                start.elapsed().as_millis()
            );
        }
        let input_ids: BTreeSet<&SegmentId> = inputs.iter().map(|meta| &meta.id).collect();
        let mut segments: Vec<Arc<SegmentMeta>> = state
            .snapshot
            .segments
            .iter()
            .filter(|meta| !input_ids.contains(&meta.id))
            .cloned()
            .collect();

        // Tombstones are published only from segments, so a delete this merge
        // takes in is lost with the segment that carried it - and the documents
        // it hid, which can live in segments the merge does not touch, would come
        // back on the next open. Carry forward every entry that is still hiding
        // a document. An entry whose document is gone from the version table
        // hides nothing and is dropped here, which is how the table shrinks.
        let carried: Vec<(SeqNo, String)> = state
            .snapshot
            .deletes
            .iter()
            .filter(|(id, _)| state.snapshot.is_deleted(id))
            .map(|(id, seq_no)| (*seq_no, id.clone()))
            .collect();

        if let Some(start) = probe {
            eprintln!(
                "codel-timing:   merge-tombstone-check {} ms",
                start.elapsed().as_millis()
            );
        }
        if !live.is_empty() || !carried.is_empty() {
            let min_seq = live
                .iter()
                .map(|doc| doc.seq_no)
                .chain(carried.iter().map(|(seq_no, _)| *seq_no))
                .min()
                .unwrap_or_default();
            let max_seq = live
                .iter()
                .map(|doc| doc.seq_no)
                .chain(carried.iter().map(|(seq_no, _)| *seq_no))
                .max()
                .unwrap_or_default();
            let mut writer = SegmentWriter::new(&self.dir, SHARD_SCHEMA_VERSION, 0, 0)?;
            if !live.is_empty() {
                write_docs(&mut writer, &live)?;
            }
            if !carried.is_empty() {
                let borrowed: Vec<(u64, &str)> = carried
                    .iter()
                    .map(|(seq_no, id)| (*seq_no, id.as_str()))
                    .collect();
                writer.add_section(SectionType::Tombstones, encode_tombstones_v2(&borrowed))?;
            }
            let meta = writer.finish(live.len() as u64, min_seq, max_seq)?;
            let meta = rebase_segment(&self.dir, meta)?;
            segments.push(Arc::new(meta));
        }
        if let Some(start) = probe {
            eprintln!(
                "codel-timing:   merge-write {} ms",
                start.elapsed().as_millis()
            );
        }
        // Keep the merged segment in creation order: it carries sequences older
        // than some of the segments it replaces, and the version table resolves
        // by sequence number anyway, so order only has to be stable.
        segments.sort_by_key(|meta| meta.created_at_ms);

        // Delete entries are kept as they are. Dropping one is only safe when
        // no listed segment still holds a copy old enough for the delete to be
        // the only thing hiding it, and that needs the resolved version table
        // rather than segment metadata; upstream keeps a linearizable "safe
        // delete seq" watermark for exactly this. Retaining an entry costs a map
        // slot and never resurrects a document, because `is_deleted` compares
        // the delete sequence against the copy actually resolved.
        let deletes = Arc::clone(&state.snapshot.deletes);
        let published = self.publish(&mut state, segments, deletes)?;

        // Only now may the inputs go: the snapshot that replaces them is
        // already published and durable in the manifest.
        for meta in &inputs {
            let _ = std::fs::remove_file(&meta.seg_path);
            if !meta.sidx_path.is_empty() {
                let _ = std::fs::remove_file(&meta.sidx_path);
            }
        }
        crate::storage::fsync_dir(&self.dir)?;
        Ok(published)
    }

    /// Run the configured merge policy once and merge every group it selects.
    ///
    /// Returns the number of merges performed.
    pub fn merge_pass(&self) -> Result<usize> {
        let policy = &self.config.merge_policy;
        let metas: Vec<SegmentMeta> = self
            .snapshot()
            .segments
            .iter()
            .map(|meta| (**meta).clone())
            .collect();
        let groups = policy.select_merges(&metas);
        if std::env::var_os("CODEL_TIMING").is_some() {
            eprintln!(
                "codel-timing: merge-pass groups {:?} of {} segments",
                groups,
                metas.len()
            );
        }
        let mut performed = 0;
        for group in groups {
            self.merge(&group)?;
            performed += 1;
        }
        Ok(performed)
    }

    /// Delete segment files the current snapshot does not reference.
    ///
    /// A crash between "segment durable" and "manifest published" leaves a
    /// segment nothing points at. Those files are garbage, and they are the only
    /// files this removes: everything the snapshot lists is left alone.
    pub fn gc_orphans(&self) -> Result<usize> {
        let snapshot = self.snapshot();
        let live: BTreeSet<PathBuf> = snapshot
            .segments
            .iter()
            .flat_map(|meta| {
                let mut paths = vec![PathBuf::from(&meta.seg_path)];
                if !meta.sidx_path.is_empty() {
                    paths.push(PathBuf::from(&meta.sidx_path));
                }
                paths
            })
            .collect();
        let mut removed = 0;
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name == MANIFEST_FILE || name.starts_with("manifest.json.") {
                continue;
            }
            let is_segment_file = name.ends_with(".seg") || name.ends_with(".sidx");
            if is_segment_file && !live.contains(&path) {
                std::fs::remove_file(&path)?;
                removed += 1;
            }
        }
        if removed > 0 {
            crate::storage::fsync_dir(&self.dir)?;
        }
        Ok(removed)
    }

    fn write_state(&self) -> std::sync::RwLockWriteGuard<'_, ShardState> {
        match self.state.write() {
            Ok(state) => state,
            // A panic while holding the write lock cannot leave the state
            // half-written: every field is replaced wholesale below and the
            // snapshot is only ever swapped as one `Arc`.
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn publish(
        &self,
        state: &mut ShardState,
        segments: Vec<Arc<SegmentMeta>>,
        deletes: Arc<DeleteTable>,
    ) -> Result<Arc<ShardSnapshot>> {
        let generation = state.snapshot.generation + 1;
        let max_seq_no = segments
            .iter()
            .map(|meta| meta.max_seq_no)
            .max()
            .unwrap_or(state.snapshot.max_seq_no);
        let snapshot = Arc::new(ShardSnapshot {
            generation,
            max_seq_no,
            segments,
            deletes,
            versions: OnceLock::new(),
        });
        // Durability before visibility: the manifest names the new segment list
        // before any reader can resolve it.
        self.write_manifest(&snapshot)?;
        state.snapshot = Arc::clone(&snapshot);
        Ok(snapshot)
    }

    fn write_manifest(&self, snapshot: &ShardSnapshot) -> Result<()> {
        let manifest = Manifest {
            format_version: MANIFEST_FORMAT_VERSION,
            generation: snapshot.generation,
            max_seq_no: snapshot.max_seq_no,
            segments: snapshot
                .segments
                .iter()
                .map(|meta| {
                    let mut stored = (**meta).clone();
                    stored.seg_path = file_name_of(&stored.seg_path);
                    if !stored.sidx_path.is_empty() {
                        stored.sidx_path = file_name_of(&stored.sidx_path);
                    }
                    stored
                })
                .collect(),
        };
        let bytes = serde_json::to_vec_pretty(&manifest).map_err(|error| {
            StorageError::IncompatibleDataDir(format!("could not encode manifest: {error}"))
        })?;
        let path = self.dir.join(MANIFEST_FILE);
        let tmp = self.dir.join(format!("{MANIFEST_FILE}.tmp"));
        {
            use std::io::Write as _;
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        std::fs::rename(&tmp, &path)?;
        crate::storage::fsync_dir(&self.dir)?;
        Ok(())
    }
}

fn rebase_segment(dir: &Path, mut meta: SegmentMeta) -> Result<SegmentMeta> {
    meta.seg_path = join_path(dir, &meta.seg_path);
    if !meta.sidx_path.is_empty() {
        meta.sidx_path = join_path(dir, &meta.sidx_path);
    }
    Ok(meta)
}

fn rebase_segments(dir: &Path, segments: Vec<SegmentMeta>) -> Result<Vec<SegmentMeta>> {
    segments
        .into_iter()
        .map(|meta| rebase_segment(dir, meta))
        .collect()
}

/// The file name of a segment path.
///
/// The manifest records locations relative to the shard directory, so a store
/// keeps working after it is copied or moved.
fn file_name_of(path: &str) -> String {
    Path::new(path).file_name().map_or_else(
        || path.to_owned(),
        |name| name.to_string_lossy().to_string(),
    )
}

/// Resolve a manifest path against the shard directory.
///
/// The manifest records file names; one written by an older build can still
/// carry the absolute path it was written at, and its file name is the same
/// file under this directory. Anchoring by name is what keeps a moved store
/// reading its own segments - and keeps `gc_orphans` from deleting every
/// segment as an orphan because the manifest named another directory.
fn join_path(dir: &Path, relative: &str) -> String {
    dir.join(file_name_of(relative))
        .to_string_lossy()
        .to_string()
}

/// Union every tombstone section into one delete table.
fn load_deletes(segments: &[Arc<SegmentMeta>]) -> Result<DeleteTable> {
    let mut deletes = DeleteTable::new();
    for segment in segments {
        let reader = SegmentReader::open(&segment.seg_path)?;
        let Some(bytes) = reader.section(SectionType::Tombstones)? else {
            continue;
        };
        let Some(pairs) = decode_tombstones_v2(bytes) else {
            return Err(StorageError::CorruptSection {
                section: "Tombstones",
                reason: format!(
                    "segment {} has an undecodable tombstone section",
                    segment.id
                ),
            });
        };
        for (seq_no, id) in pairs {
            let entry = deletes.entry(id).or_insert(seq_no);
            *entry = (*entry).max(seq_no);
        }
    }
    Ok(deletes)
}

/// Segment metadata for every `.seg` file in `dir` (used on first open).
fn discover_segments(dir: &Path) -> Result<Vec<SegmentMeta>> {
    let mut metas = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "seg") {
            continue;
        }
        let reader = SegmentReader::open(&path)?;
        let header = reader.header().clone();
        let file_name = entry.file_name().to_string_lossy().to_string();
        let id = file_name.trim_end_matches(".seg").to_owned();
        metas.push(SegmentMeta {
            sidx_path: dir.join(format!("{id}.sidx")).to_string_lossy().to_string(),
            seg_path: path.to_string_lossy().to_string(),
            id,
            doc_count: header.doc_count,
            size_bytes: std::fs::metadata(&path)?.len(),
            min_seq_no: header.min_seq_no,
            max_seq_no: header.max_seq_no,
            created_at_ms: header.created_at_ms,
            has_tombstones: header.flags & 0x0001 != 0,
        });
    }
    metas.sort_by_key(|meta| meta.created_at_ms);
    Ok(metas)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::segment::SkipIndex;
    use serde_json::json;

    fn doc(id: &str, body: &str) -> (String, Value) {
        (id.to_owned(), json!({ "text": body }))
    }

    fn shard() -> (tempfile::TempDir, Shard) {
        let dir = tempfile::tempdir().unwrap();
        let shard = Shard::open(dir.path()).unwrap();
        (dir, shard)
    }

    #[test]
    fn a_stored_section_from_before_the_columnar_codec_is_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = serde_json::to_vec(&[
            StoredDoc::new("a", json!({ "text": "alpha" }), 1),
            StoredDoc::new("b", json!({ "text": "beta" }), 2),
        ])
        .unwrap();
        let mut writer = SegmentWriter::new(dir.path(), SHARD_SCHEMA_VERSION, 0, 0).unwrap();
        writer.add_section(SectionType::Stored, legacy).unwrap();
        writer.finish(2, 1, 2).unwrap();

        let shard = Shard::open(dir.path()).unwrap();
        let snapshot = shard.snapshot();
        assert_eq!(snapshot.live_docs(), 2);
        assert_eq!(
            snapshot.doc("b").unwrap().unwrap().source,
            json!({ "text": "beta" })
        );
        assert!(
            snapshot
                .segment_columns(&snapshot.segments()[0].id)
                .unwrap()
                .is_none(),
            "a legacy segment has no column section, so a column query finds nothing"
        );
        assert!(
            snapshot
                .numeric_range_ids("text", 0.0, 1.0, true, true)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_document_body_round_trips_through_the_stored_codec() {
        let (dir, shard) = shard();
        let body = json!({
            "status": 404,
            "ratio": 0.25,
            "method": "POST",
            "nested": { "a": [1, 2, { "b": null }] },
            "flag": true,
        });
        shard.append(vec![("a".to_owned(), body.clone())]).unwrap();
        drop(shard);

        let reopened = Shard::open(dir.path()).unwrap();
        assert_eq!(reopened.snapshot().doc("a").unwrap().unwrap().source, body);
    }

    #[test]
    fn column_queries_answer_before_reading_bodies_and_honour_liveness() {
        let (dir, shard) = shard();
        shard
            .append(vec![
                ("a".to_owned(), json!({ "status": 200, "method": "GET" })),
                ("b".to_owned(), json!({ "status": 404, "method": "POST" })),
                ("c".to_owned(), json!({ "status": 500, "method": "GET" })),
            ])
            .unwrap();
        let snapshot = shard.snapshot();
        assert_eq!(
            snapshot
                .numeric_range_ids("status", 200.0, 499.0, true, true)
                .unwrap(),
            vec!["a".to_owned(), "b".to_owned()]
        );
        assert_eq!(
            snapshot.keyword_match_ids("method", "GET").unwrap(),
            vec!["a".to_owned(), "c".to_owned()]
        );
        assert!(
            snapshot
                .keyword_match_ids("status", "GET")
                .unwrap()
                .is_empty(),
            "a numeric column answers no keyword term"
        );
        assert!(
            snapshot
                .numeric_range_ids("missing", 0.0, 1e9, true, true)
                .unwrap()
                .is_empty()
        );

        // A delete and a supersede are both visible to the column query.
        let after_delete = shard.delete(vec!["a".to_owned()]).unwrap();
        assert_eq!(
            after_delete
                .numeric_range_ids("status", 200.0, 499.0, true, true)
                .unwrap(),
            vec!["b".to_owned()]
        );
        shard
            .append(vec![(
                "c".to_owned(),
                json!({ "status": 201, "method": "GET" }),
            )])
            .unwrap();
        let snapshot = shard.snapshot();
        assert_eq!(
            snapshot.keyword_match_ids("method", "GET").unwrap(),
            vec!["c".to_owned()],
            "the superseded copy is filtered out, the newest one is kept"
        );
        assert!(
            snapshot
                .numeric_range_ids("status", 500.0, 500.0, true, true)
                .unwrap()
                .is_empty(),
            "c no longer has status 500"
        );

        // Merging rewrites the column section of the merged output.
        let ids: Vec<SegmentId> = snapshot
            .segments()
            .iter()
            .map(|meta| meta.id.clone())
            .collect();
        let merged = shard.merge(&ids).unwrap();
        assert_eq!(merged.live_docs(), 2);
        assert_eq!(
            merged
                .numeric_range_ids("status", 200.0, 250.0, true, true)
                .unwrap(),
            vec!["c".to_owned()]
        );

        drop(shard);
        let reopened = Shard::open(dir.path()).unwrap();
        let snapshot = reopened.snapshot();
        assert_eq!(
            snapshot.keyword_match_ids("method", "GET").unwrap(),
            vec!["c".to_owned()]
        );
        assert_eq!(
            snapshot
                .numeric_range_ids("status", 400.0, 499.0, true, true)
                .unwrap(),
            vec!["b".to_owned()]
        );
        assert_eq!(
            snapshot.doc("b").unwrap().unwrap().source,
            json!({ "status": 404, "method": "POST" })
        );
    }

    #[test]
    fn a_column_filter_hydrates_only_the_rows_it_matched() {
        let dir = tempfile::tempdir().unwrap();
        let body = "x".repeat(512);
        let docs: Vec<StoredDoc> = (0..200)
            .map(|index| {
                StoredDoc::new(
                    format!("d{index}"),
                    json!({ "text": body, "status": index }),
                    index as u64 + 1,
                )
            })
            .collect();
        let mut writer = SegmentWriter::new(dir.path(), SHARD_SCHEMA_VERSION, 0, 0).unwrap();
        writer
            .add_section(SectionType::Stored, encode_stored(&docs).unwrap())
            .unwrap();
        let meta = rebase_segment(
            dir.path(),
            writer
                .finish(docs.len() as u64, 1, docs.len() as u64)
                .unwrap(),
        )
        .unwrap();

        let rows = read_stored_ids(&meta, &[199]).unwrap();
        assert_eq!(
            rows,
            vec![(199, "d199".to_owned(), 200)],
            "a keyed read returns the matched row, not the whole segment"
        );
        assert!(
            read_stored_ids(&meta, &[500]).unwrap().is_empty(),
            "an ordinal past the last row is dropped, never an error"
        );
        assert_eq!(
            read_stored_ids(&meta, &[3, 1, 3]).unwrap(),
            vec![(1, "d1".to_owned(), 2), (3, "d3".to_owned(), 4)],
            "ascending ordinal order, repeated ordinals collapsed"
        );
    }

    #[test]
    fn live_documents_reads_each_segment_once_and_keeps_the_newest_copy() {
        let (_dir, shard) = shard();
        shard
            .append(vec![doc("a", "first"), doc("b", "beta"), doc("c", "gamma")])
            .unwrap();
        shard.append(vec![doc("a", "second")]).unwrap();
        shard.delete(vec!["c".to_owned()]).unwrap();
        let snapshot = shard.snapshot();

        let live = snapshot.live_documents().unwrap();
        assert_eq!(
            live.iter().map(|doc| doc.id.as_str()).collect::<Vec<_>>(),
            vec!["a", "b"],
            "id order, newest copy per id, deletes dropped"
        );
        assert_eq!(live[0].source, json!({ "text": "second" }));
        assert_eq!(live[1].source, json!({ "text": "beta" }));

        // A point read resolves the same copy the scan returns.
        let point = snapshot.doc("a").unwrap().unwrap();
        assert_eq!(point.seq_no, live[0].seq_no);
        assert_eq!(point.source, live[0].source);
        assert!(snapshot.doc("c").unwrap().is_none());
    }

    #[test]
    fn the_live_walk_visits_each_document_once_with_its_own_column_value() {
        let (_dir, shard) = shard();
        shard
            .append(vec![
                ("a".to_owned(), json!({ "f": 11 })),
                ("b".to_owned(), json!({ "f": 22 })),
                ("c".to_owned(), json!({ "text": "no column" })),
            ])
            .unwrap();
        shard
            .append(vec![("a".to_owned(), json!({ "f": 33 }))])
            .unwrap();
        shard.delete(vec!["b".to_owned()]).unwrap();
        let snapshot = shard.snapshot();

        let mut numbers: Vec<(String, Option<i64>)> = Vec::new();
        snapshot
            .for_each_live_number("f", &mut |id, value| numbers.push((id.to_owned(), value)))
            .unwrap();
        numbers.sort();
        assert_eq!(
            numbers,
            vec![
                ("a".to_owned(), Some(33.0_f64.to_bits() as i64)),
                ("c".to_owned(), None),
            ],
            "newest copy per id, deletes dropped, and a row without the column \
             visited with no value instead of skipped"
        );

        let mut ids: Vec<String> = Vec::new();
        snapshot
            .for_each_live_id(&mut |id| ids.push(id.to_owned()))
            .unwrap();
        ids.sort();
        assert_eq!(
            ids,
            vec!["a".to_owned(), "c".to_owned()],
            "the id walk answers the same live set without decoding a column"
        );
    }

    #[test]
    fn the_watermarked_walk_answers_only_what_moved_after_it() {
        let (_dir, shard) = shard();
        shard
            .append(vec![
                ("a".to_owned(), json!({ "f": 11 })),
                ("b".to_owned(), json!({ "f": 22 })),
            ])
            .unwrap();
        let snapshot = shard.snapshot();
        let watermark = snapshot.doc("b").unwrap().expect("present").seq_no;
        drop(snapshot);

        shard
            .append(vec![("a".to_owned(), json!({ "f": 33 }))])
            .unwrap();
        shard.delete(vec!["b".to_owned()]).unwrap();
        let snapshot = shard.snapshot();

        let mut visited: Vec<String> = Vec::new();
        snapshot
            .for_each_live_id_after(watermark, &mut |id| visited.push(id.to_owned()))
            .unwrap();
        assert_eq!(
            visited,
            vec!["a".to_owned()],
            "only the copy appended after the watermark is visited, and the \
             newest copy is the one that answers for it"
        );

        let mut numbers: Vec<(String, Option<i64>)> = Vec::new();
        snapshot
            .for_each_live_number_after("f", watermark, &mut |id, value| {
                numbers.push((id.to_owned(), value));
            })
            .unwrap();
        assert_eq!(
            numbers,
            vec![("a".to_owned(), Some(33.0_f64.to_bits() as i64))],
            "the value is the one the newest copy carries, not the one below \
             the watermark"
        );

        let mut none: Vec<String> = Vec::new();
        snapshot
            .for_each_live_id_after(u64::MAX, &mut |id| none.push(id.to_owned()))
            .unwrap();
        assert!(none.is_empty(), "nothing sits above the top of the range");

        let mut all: Vec<String> = Vec::new();
        snapshot
            .for_each_live_id_after(0, &mut |id| all.push(id.to_owned()))
            .unwrap();
        all.sort();
        assert_eq!(
            all,
            vec!["a".to_owned()],
            "a watermark at the bottom is the unconditional walk, which drops \
             the deleted document"
        );
    }

    #[test]
    fn take_all_live_resolves_the_same_rows_the_by_id_scan_returns() {
        let (_dir, shard) = shard();
        shard
            .append(vec![doc("a", "first"), doc("b", "beta"), doc("c", "gamma")])
            .unwrap();
        shard.append(vec![doc("a", "second")]).unwrap();
        shard
            .append(vec![doc("d", "delta"), doc("b", "beta-again")])
            .unwrap();
        shard.delete(vec!["c".to_owned()]).unwrap();
        shard.delete(vec!["a".to_owned()]).unwrap();
        let snapshot = shard.snapshot();

        // The merge path answers by hash order, the by-id path in id order:
        // the rows have to be the same set of newest live copies either way.
        let mut scanned: Vec<(String, u64, Value)> = snapshot
            .take_all_live()
            .unwrap()
            .into_iter()
            .map(|doc| (doc.id, doc.seq_no, doc.source))
            .collect();
        let mut expected: Vec<(String, u64, Value)> = snapshot
            .live_documents()
            .unwrap()
            .into_iter()
            .map(|doc| (doc.id, doc.seq_no, doc.source))
            .collect();
        scanned.sort_by(|left, right| left.0.cmp(&right.0));
        expected.sort_by(|left, right| left.0.cmp(&right.0));
        assert_eq!(
            scanned, expected,
            "every live copy, newest version, deletes dropped"
        );
        assert_eq!(
            scanned
                .iter()
                .map(|(id, _, source)| (id.as_str(), source.clone()))
                .collect::<Vec<_>>(),
            vec![
                ("b", json!({ "text": "beta-again" })),
                ("d", json!({ "text": "delta" }))
            ],
            "the newest copy wins and the tombstoned ids are gone"
        );
    }

    #[test]
    fn an_append_publishes_one_segment_and_its_documents() {
        let (_dir, shard) = shard();
        let snapshot = shard
            .append(vec![doc("a", "alpha"), doc("b", "beta")])
            .unwrap();

        assert_eq!(snapshot.generation(), 1);
        assert_eq!(snapshot.segments().len(), 1);
        assert_eq!(snapshot.doc_count(), 2);
        assert_eq!(snapshot.live_docs(), 2);
        assert_eq!(
            snapshot.doc("a").unwrap().unwrap().source,
            json!({ "text": "alpha" })
        );
        assert!(snapshot.doc("missing").unwrap().is_none());
    }

    #[test]
    fn a_commit_writes_tombstones_and_documents_as_one_segment() {
        let (dir, shard) = shard();
        shard
            .append(vec![doc("a", "alpha"), doc("b", "beta")])
            .unwrap();
        let generation = shard.snapshot().generation();
        let snapshot = shard
            .commit(vec![doc("c", "gamma")], vec!["a".to_owned()])
            .unwrap();

        assert_eq!(
            snapshot.generation(),
            generation + 1,
            "one commit is one publication, so the generation advances once"
        );
        assert_eq!(snapshot.segments().len(), 2);
        assert!(snapshot.is_deleted("a"));
        assert!(snapshot.doc("a").unwrap().is_none());
        assert_eq!(
            snapshot.doc("c").unwrap().unwrap().source,
            json!({ "text": "gamma" }),
            "the documents of the commit are live in it"
        );
        // The tombstones travel in the same segment as the documents, so the
        // reopen has to find both in one file.
        let committed = snapshot.segments()[1].clone();
        drop(snapshot);
        drop(shard);
        let reopened = Shard::open(dir.path()).unwrap();
        let reopened = reopened.snapshot();
        assert_eq!(reopened.live_docs(), 2);
        assert!(reopened.is_deleted("a"));
        assert_eq!(
            reopened.doc("c").unwrap().unwrap().source,
            json!({ "text": "gamma" })
        );
        assert_eq!(
            reopened.segments()[1].id,
            committed.id,
            "the commit appended exactly one segment"
        );
    }

    #[test]
    fn a_commit_of_one_document_and_one_tombstone_shares_the_commit_order() {
        let (_dir, shard) = shard();
        shard.append(vec![doc("a", "alpha")]).unwrap();
        // The tombstone takes the lower sequence number, so a commit that both
        // hides and writes the same id resolves to the copy it wrote.
        let snapshot = shard
            .commit(vec![doc("a", "second")], vec!["a".to_owned()])
            .unwrap();

        assert!(!snapshot.is_deleted("a"));
        assert_eq!(
            snapshot.doc("a").unwrap().unwrap().source,
            json!({ "text": "second" })
        );
    }

    #[test]
    fn an_empty_commit_publishes_nothing() {
        let (_dir, shard) = shard();
        let before = shard.append(vec![doc("a", "alpha")]).unwrap();
        let after = shard.commit(Vec::new(), Vec::new()).unwrap();

        assert_eq!(after.generation(), before.generation());
        assert_eq!(after.segments().len(), 1);
    }

    #[test]
    fn a_snapshot_is_point_in_time_across_later_writes() {
        let (_dir, shard) = shard();
        let before = shard.append(vec![doc("a", "alpha")]).unwrap();
        shard.append(vec![doc("b", "beta")]).unwrap();

        assert_eq!(before.live_docs(), 1);
        assert!(before.doc("b").unwrap().is_none());
        let after = shard.snapshot();
        assert_eq!(after.live_docs(), 2);
        assert_eq!(after.generation(), before.generation() + 1);
    }

    #[test]
    fn a_newer_copy_of_an_id_supersedes_the_older_one() {
        let (_dir, shard) = shard();
        shard.append(vec![doc("a", "first")]).unwrap();
        shard.append(vec![doc("a", "second")]).unwrap();

        let snapshot = shard.snapshot();
        assert_eq!(snapshot.doc_count(), 2, "both copies are written");
        assert_eq!(snapshot.live_docs(), 1, "only the newest is live");
        assert_eq!(
            snapshot.doc("a").unwrap().unwrap().source,
            json!({ "text": "second" })
        );
    }

    #[test]
    fn a_delete_hides_the_document_and_survives_a_reopen() {
        let (dir, shard) = shard();
        shard
            .append(vec![doc("a", "alpha"), doc("b", "beta")])
            .unwrap();
        shard.delete(vec!["a".to_owned()]).unwrap();

        let snapshot = shard.snapshot();
        assert!(snapshot.doc("a").unwrap().is_none());
        assert!(snapshot.is_deleted("a"));
        assert_eq!(snapshot.live_docs(), 1);

        drop(shard);
        let reopened = Shard::open(dir.path()).unwrap();
        let snapshot = reopened.snapshot();
        assert_eq!(snapshot.live_docs(), 1);
        assert!(
            snapshot.doc("a").unwrap().is_none(),
            "the tombstone section is the only record a delete needs"
        );
        assert_eq!(
            snapshot.doc("b").unwrap().unwrap().source,
            json!({ "text": "beta" })
        );
    }

    #[test]
    fn a_reopened_shard_continues_the_sequence_numbers() {
        let (dir, shard) = shard();
        shard.append(vec![doc("a", "alpha")]).unwrap();
        let last_seq = shard.snapshot().max_seq_no();
        drop(shard);

        let reopened = Shard::open(dir.path()).unwrap();
        let snapshot = reopened.append(vec![doc("b", "beta")]).unwrap();
        assert!(
            snapshot.max_seq_no() > last_seq,
            "a reopen must not reuse a sequence number a delete could be older than"
        );
        assert_eq!(snapshot.live_docs(), 2);
    }

    #[test]
    fn a_merge_drops_tombstones_and_superseded_copies_and_unlinks_its_inputs() {
        let (_dir, shard) = shard();
        shard.append(vec![doc("a", "first")]).unwrap();
        shard.append(vec![doc("b", "beta")]).unwrap();
        shard.append(vec![doc("a", "second")]).unwrap();
        let withdelete = shard.delete(vec!["b".to_owned()]).unwrap();
        assert_eq!(
            withdelete.segments().len(),
            4,
            "3 appends + 1 tombstone segment"
        );

        let inputs: Vec<SegmentId> = withdelete
            .segments()
            .iter()
            .map(|meta| meta.id.clone())
            .collect();
        let merged = shard.merge(&inputs).unwrap();

        assert_eq!(
            merged.segments().len(),
            1,
            "the batch collapses to one segment"
        );
        assert_eq!(merged.live_docs(), 1, "a→second survives, b is deleted");
        assert_eq!(
            merged.doc("a").unwrap().unwrap().source,
            json!({ "text": "second" })
        );
        assert!(merged.doc("b").unwrap().is_none());

        for id in &inputs {
            let path = shard.dir().join(format!("{id}.seg"));
            assert!(
                !path.exists(),
                "a merged input segment is unlinked after the publish"
            );
        }
        // The merged output is durable: a reopen finds the same live document.
        let reopened = Shard::open(shard.dir()).unwrap();
        assert_eq!(reopened.snapshot().live_docs(), 1);
        assert_eq!(
            reopened.snapshot().doc("a").unwrap().unwrap().source,
            json!({ "text": "second" })
        );
    }

    #[test]
    fn a_merge_carries_forward_a_delete_for_a_document_it_does_not_take_in() {
        let (_dir, shard) = shard();
        shard.append(vec![doc("a", "keep")]).unwrap();
        shard.append(vec![doc("b", "drop")]).unwrap();
        let withdelete = shard.delete(vec!["b".to_owned()]).unwrap();

        // Merge the first append together with the tombstone segment. The
        // document the delete hides lives in a segment the merge leaves alone,
        // so the delete has to survive in the merged output - otherwise it is
        // lost with the segment that carried it.
        let segments = withdelete.segments();
        let inputs = vec![segments[0].id.clone(), segments[2].id.clone()];
        let merged = shard.merge(&inputs).unwrap();
        assert!(merged.doc("b").unwrap().is_none());

        let reopened = Shard::open(shard.dir()).unwrap();
        assert!(
            reopened.snapshot().doc("b").unwrap().is_none(),
            "the delete outlives the merge that took in its tombstone segment"
        );
        assert_eq!(reopened.snapshot().live_docs(), 1);
        assert!(reopened.snapshot().doc("a").unwrap().is_some());
    }

    #[test]
    fn a_second_merge_of_one_segment_batch_keeps_the_newest_copy_across_inputs() {
        let (_dir, shard) = shard();
        let first = shard.append(vec![doc("a", "old")]).unwrap();
        let second = shard.append(vec![doc("a", "new")]).unwrap();
        let ids: Vec<SegmentId> = second
            .segments()
            .iter()
            .filter(|meta| first.segments().iter().all(|older| older.id != meta.id))
            .map(|meta| meta.id.clone())
            .collect();
        assert_eq!(ids.len(), 1);

        // Merge the older copy together with the newer one: the newer wins.
        let merged = shard
            .merge(&[first.segments()[0].id.clone(), ids[0].clone()])
            .unwrap();
        assert_eq!(merged.live_docs(), 1);
        assert_eq!(
            merged.doc("a").unwrap().unwrap().source,
            json!({ "text": "new" })
        );
    }

    #[test]
    fn the_merge_policy_merges_accumulated_small_segments() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = ShardConfig::default();
        config.merge_policy.min_merge_count = 3;
        let shard = Shard::open_with(dir.path(), config).unwrap();
        for index in 0..3 {
            shard
                .append(vec![doc(&format!("d{index}"), "body")])
                .unwrap();
        }
        assert_eq!(shard.snapshot().segments().len(), 3);

        let merges = shard.merge_pass().unwrap();
        assert_eq!(merges, 1);
        assert_eq!(shard.snapshot().segments().len(), 1);
        assert_eq!(shard.snapshot().live_docs(), 3);
    }

    #[test]
    fn garbage_collection_removes_only_segments_no_snapshot_references() {
        let (_dir, shard) = shard();
        let snapshot = shard.append(vec![doc("a", "alpha")]).unwrap();
        let orphan = {
            let mut writer = SegmentWriter::new(shard.dir(), SHARD_SCHEMA_VERSION, 0, 0).unwrap();
            writer
                .add_section(
                    SectionType::Stored,
                    encode_stored(&[StoredDoc::new("ghost", json!({}), 99)]).unwrap(),
                )
                .unwrap();
            writer.finish(1, 99, 99).unwrap()
        };
        let orphan_path = shard.dir().join(&orphan.seg_path);
        assert!(orphan_path.exists());

        let removed = shard.gc_orphans().unwrap();
        assert_eq!(removed, 2, "the segment and its .sidx side-car");
        assert!(!orphan_path.exists());
        for meta in snapshot.segments() {
            assert!(Path::new(&meta.seg_path).exists());
            assert!(Path::new(&meta.sidx_path).exists());
        }
    }

    /// A store that is copied or moved reads the segments next to it, and
    /// garbage collection keeps them: the manifest names file names, not the
    /// absolute directory it was written at.
    #[test]
    fn a_moved_shard_reads_its_own_segments() {
        let origin = tempfile::tempdir().unwrap();
        {
            let shard = Shard::open(origin.path()).unwrap();
            shard
                .append(vec![doc("a", "alpha"), doc("b", "beta")])
                .unwrap();
        }
        let manifest = std::fs::read_to_string(origin.path().join(MANIFEST_FILE)).unwrap();
        assert!(
            !manifest.contains(&*origin.path().to_string_lossy()),
            "the manifest must not record the directory it was written at: {manifest}"
        );

        let moved = tempfile::tempdir().unwrap();
        for entry in std::fs::read_dir(origin.path()).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), moved.path().join(entry.file_name())).unwrap();
        }

        let shard = Shard::open(moved.path()).unwrap();
        let snapshot = shard.snapshot();
        assert_eq!(snapshot.live_docs(), 2);
        assert_eq!(
            snapshot.doc("b").unwrap().unwrap().source,
            json!({ "text": "beta" })
        );
        for meta in snapshot.segments() {
            assert!(
                Path::new(&meta.seg_path).starts_with(moved.path()),
                "a segment resolved outside the moved shard: {}",
                meta.seg_path
            );
        }
        assert_eq!(
            shard.gc_orphans().unwrap(),
            0,
            "the live segments are not orphans"
        );
        assert_eq!(shard.snapshot().live_docs(), 2);
    }

    /// The batched read answers exactly what the point reads answer: the
    /// newest copy of an id spread over segments, nothing for a deleted one,
    /// nothing for an id the shard never held, and an answer that survives a
    /// segment without its `.sidx` side-car.
    #[test]
    fn a_batched_read_answers_what_point_reads_answer() {
        let (_dir, shard) = shard();
        shard
            .append(vec![doc("a", "first"), doc("b", "beta"), doc("c", "gamma")])
            .unwrap();
        shard
            .append(vec![doc("a", "second"), doc("d", "delta")])
            .unwrap();
        shard
            .append(vec![doc("e", "epsilon"), doc("gone", "ephemeral")])
            .unwrap();
        let snapshot = shard.delete(vec!["gone".to_owned()]).unwrap();
        assert_eq!(snapshot.live_docs(), 5);

        let ids = ["a", "b", "c", "d", "e", "gone", "absent"];
        let batched = snapshot.docs(&ids).unwrap();
        for id in ids {
            let single = snapshot.doc(id).unwrap();
            assert_eq!(
                batched.get(id).map(|doc| doc.source.clone()),
                single.map(|doc| doc.source),
                "the batched read disagrees with the point read for {id}"
            );
            assert_eq!(
                batched.get(id).map(|doc| doc.seq_no),
                snapshot.doc(id).unwrap().map(|doc| doc.seq_no),
                "the batched read returned the wrong copy of {id}"
            );
        }
        assert_eq!(
            batched.get("a").map(|doc| doc.source.clone()),
            Some(json!({ "text": "second" })),
            "the newest copy of `a` wins"
        );
        assert!(!batched.contains_key("gone"), "a deleted id is not live");

        // A segment whose side-car is gone cannot name its rows, so the batched
        // read has to scan the identity columns to find them.
        for meta in snapshot.segments() {
            let _ = std::fs::remove_file(&meta.sidx_path);
        }
        let without_sidecars = shard.snapshot().docs(&ids).unwrap();
        assert_eq!(
            without_sidecars.len(),
            batched.len(),
            "a missing side-car must not cost an answer"
        );
        for (id, doc) in &batched {
            assert_eq!(
                without_sidecars.get(id).map(|doc| doc.source.clone()),
                Some(doc.source.clone()),
                "{id} must answer the same without a side-car"
            );
        }
    }

    /// A point read resolves the row through the segment's `.sidx` side-car,
    /// so `locate` reports the real segment-local ordinal and not the `0`
    /// placeholder a segment without one has to settle for.
    #[test]
    fn a_point_read_takes_the_ordinal_from_the_skip_index() {
        let (_dir, shard) = shard();
        let snapshot = shard
            .append(vec![doc("a", "alpha"), doc("b", "beta"), doc("c", "gamma")])
            .unwrap();

        let located = snapshot.locate("c").unwrap();
        assert_eq!(
            located.ordinal, 2,
            "`c` is the third row, so the side-car must say 2"
        );
        assert_eq!(
            snapshot.doc("c").unwrap().unwrap().source,
            json!({ "text": "gamma" })
        );

        // Remove the side-cars: the point read still answers, and `locate`
        // falls back to the documented `0` hint.
        for meta in snapshot.segments() {
            std::fs::remove_file(&meta.sidx_path).unwrap();
        }
        assert_eq!(
            snapshot.locate("c").unwrap().ordinal,
            0,
            "no side-car means no ordinal to report"
        );
        assert_eq!(
            snapshot.doc("c").unwrap().unwrap().source,
            json!({ "text": "gamma" }),
            "a missing side-car costs the scan, it must not cost the answer"
        );
    }

    /// The side-car can only make the read cheaper: a table that names a row
    /// holding a different copy falls back to the scan instead of answering
    /// with the wrong document.
    #[test]
    fn a_stale_skip_index_cannot_change_a_point_read() {
        let (_dir, shard) = shard();
        let snapshot = shard
            .append(vec![doc("a", "alpha"), doc("b", "beta")])
            .unwrap();
        let segment = &snapshot.segments()[0];

        // Every id now points at row 0, which holds `a`, not `b`.
        let lying = SkipIndex::new(0, [("a".to_owned(), 0), ("b".to_owned(), 0)]);
        std::fs::write(&segment.sidx_path, lying.encode()).unwrap();

        assert_eq!(
            snapshot.doc("b").unwrap().unwrap().source,
            json!({ "text": "beta" }),
            "the stored row disagreed with the index, so the scan decided"
        );
    }

    /// Two copies of one id in a single segment: the side-car keeps the highest
    /// ordinal, which is the newest copy, and the point read returns it.
    #[test]
    fn a_point_read_answers_the_newest_copy_inside_one_segment() {
        let (_dir, shard) = shard();
        let snapshot = shard
            .append(vec![
                doc("dup", "old"),
                doc("other", "x"),
                doc("dup", "new"),
            ])
            .unwrap();

        assert_eq!(
            StoredSkipIndex::lookup_in_path(&snapshot.segments()[0].sidx_path, "dup"),
            Some(2),
            "row 2 is the newer copy"
        );
        assert_eq!(
            snapshot.doc("dup").unwrap().unwrap().source,
            json!({ "text": "new" })
        );
        assert_eq!(snapshot.locate("dup").unwrap().ordinal, 2);
    }
}
