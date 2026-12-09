//! Segment file format: `.seg` (data) + `.sidx` (skip index)
//!
//! ## `.seg` file layout
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────────────┐
//! │  Header  (64 bytes)                                              │
//! │    magic           [u8;4]   = "XAYA"                            │
//! │    format_version  u16      (currently 1)                       │
//! │    schema_version  u32                                           │
//! │    doc_count       u64                                           │
//! │    min_seq_no      u64                                           │
//! │    max_seq_no      u64                                           │
//! │    created_at_ms   u64      (unix epoch milliseconds)           │
//! │    flags           u16      (bit 0 = has_tombstones)            │
//! │    checksum_algo   u8       (0 = crc32c)                        │
//! │    _pad            [u8;9]                                        │
//! ├─────────────────────────────────────────────────────────────────┤
//! │  Section table length  u32                                       │
//! │  Section table entries (repeating, 25 bytes each)               │
//! │    section_type    u8                                            │
//! │    offset          u64                                           │
//! │    length          u64                                           │
//! │    crc32c          u32                                           │
//! │    _reserved       u4                                            │
//! ├─────────────────────────────────────────────────────────────────┤
//! │  Section data (arbitrary order, addressed by section table)      │
//! ├─────────────────────────────────────────────────────────────────┤
//! │  Footer  (32 bytes)                                              │
//! │    section_table_offset  u64                                     │
//! │    total_crc32c          u32  (over everything except footer)   │
//! │    _pad                  [u8;16]                                 │
//! │    magic_end             [u8;4]   = "BEEZ"                      │
//! └─────────────────────────────────────────────────────────────────┘
//! ```
//!
//! ## `.sidx` file layout
//!
//! The skip index carries `doc_id -> segment-local ordinal` for one segment,
//! plus the offset of the segment's `Stored` section.  It is what makes a
//! point read a binary search instead of a scan of the identity columns:
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────────────┐
//! │  magic           [u8;4]   = "XSDX"                              │
//! │  format_version  u16      (currently 3)                         │
//! │  flags           u16      (reserved, 0)                         │
//! │  stored_offset   u64      (Stored section offset in the `.seg`)  │
//! │  doc_count       u64                                            │
//! ├─────────────────────────────────────────────────────────────────┤
//! │  records, ascending by id hash:                                  │
//! │    id_hash       u64      (FNV-1a 64 of the doc id)              │
//! │    ordinal       u32                                            │
//! └─────────────────────────────────────────────────────────────────┘
//! ```
//!
//! The ids are not in the file.  Version 2 stored them — variable length,
//! ascending by id bytes — and a lookup had to decode every entry, so one
//! point read on a half-million-doc segment parsed a 63 MB side-car.  The
//! records are fixed width and sorted by a 64-bit hash, so a lookup is about
//! twenty 12-byte reads and no allocation.  A hash collision can only send the
//! reader to a row holding another document, which the caller's id comparison
//! catches: it costs the scan, never a wrong answer.
//!
//! A side-car with no `XSDX` magic, or with a `format_version` this build does
//! not know, decodes as "no index" rather than as corruption: side-cars
//! written by earlier builds are the 16-byte `(0, stored_offset)` stub, and a
//! segment must answer the same with or without one.  [`SegmentReader`] still
//! addresses every section through the in-file section table, so the `.seg`
//! remains readable on its own — the side-car only removes work.

use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use crc32fast::Hasher as Crc32Hasher;
use serde::{Deserialize, Serialize};
use tracing::{debug, instrument};
use uuid::Uuid;

use crate::storage::{Result, SeqNo, StorageError};

// ── Constants ─────────────────────────────────────────────────────────────────

const SEG_MAGIC: &[u8; 4] = b"XAYA";
const SEG_MAGIC_END: &[u8; 4] = b"BEEZ";
const FORMAT_VERSION: u16 = 1;
const HEADER_LEN: u64 = 64;
const FOOTER_LEN: u64 = 32;
const SECTION_ENTRY_LEN: u64 = 25; // type(1)+offset(8)+length(8)+crc(4)+reserved(4)

// ── SegmentId ─────────────────────────────────────────────────────────────────

/// Unique identifier for a segment — a UUIDv4 string.
pub type SegmentId = String;

pub fn new_segment_id() -> SegmentId {
    Uuid::new_v4().to_string()
}

// ── SectionType ───────────────────────────────────────────────────────────────

/// Identifies the kind of data stored in a segment section.
///
/// Unknown section types are **skipped** (forward compatibility: a reader built
/// against an older version of the format will silently skip sections it does
/// not understand).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SectionType {
    /// Full-text search postings lists.
    Fts = 0x01,
    /// Dense float32 vectors for ANN search.
    Vectors = 0x02,
    /// Column-store (doc-values) for sorting / aggregations.
    Columns = 0x03,
    /// Stored fields: original source JSON.
    Stored = 0x04,
    /// Tombstone bitset (roaring bitmap of deleted doc ordinals).
    Tombstones = 0x05,
    /// Schema snapshot used when writing the segment.
    Schema = 0x06,
    /// Numeric point values (1-D BKD trees) for fast range queries.
    /// One BKD tree per indexed numeric field.
    Points = 0x07,
    /// Numeric term index: `value -> doc ordinals` per repeated numeric
    /// column, so a term lookup never decodes the column (see
    /// [`term_index`](super::term_index)).
    TermIndex = 0x08,
    /// Identity rows: `(doc_id, seq_no)` in ordinal order, so a reader that
    /// names a few ordinals inflates a few hundred kilobytes rather than the
    /// whole `Stored` section, which holds every body the segment carries.
    Identity = 0x09,
    /// Unknown — read by older versions; will be skipped.
    #[serde(other)]
    Unknown = 0xFF,
}

impl SectionType {
    fn from_u8(v: u8) -> Self {
        match v {
            0x01 => Self::Fts,
            0x02 => Self::Vectors,
            0x03 => Self::Columns,
            0x04 => Self::Stored,
            0x05 => Self::Tombstones,
            0x06 => Self::Schema,
            0x07 => Self::Points,
            0x08 => Self::TermIndex,
            0x09 => Self::Identity,
            _ => Self::Unknown,
        }
    }
}

// ── Seq-aware tombstone section codec (RC4 W2 #14) ───────────────────────────
//
// `SectionType::Tombstones` payload, version 2:
//
//   "ZTB2"   4 bytes magic
//   u32      pair count
//   lz4_flex::compress_prepend_size(body) where body repeats:
//     u64  delete seq_no (LE)
//     u16  id_len (LE)
//     id_len bytes UTF-8 doc_id
//
// V2 makes acked deletes SEGMENT-DURABLE: reopen applies these pairs
// max-seq-wins against the doc entries rebuilt from `.ids`/stored, so a
// delete survives restart without its WAL entry — which is what finally
// lets WAL maintenance unpin delete-bearing shards (the pre-fix pinning
// retained one WAL generation per shard FOREVER after a single plain
// delete).  The legacy payload (a bare JSON array of doc_id strings,
// written since the 2026-07 delete-durability fix but never read) has no
// seq information and is IGNORED by `decode_tombstones_v2` — those
// deletes remain protected by WAL pinning exactly as before.

/// Encode `(delete_seq_no, doc_id)` pairs as a ZTB2 tombstone section.
pub fn encode_tombstones_v2(pairs: &[(u64, &str)]) -> Vec<u8> {
    let mut body: Vec<u8> =
        Vec::with_capacity(pairs.iter().map(|(_, id)| 8 + 2 + id.len()).sum::<usize>());
    for (seq, id) in pairs {
        body.extend_from_slice(&seq.to_le_bytes());
        body.extend_from_slice(&(id.len() as u16).to_le_bytes());
        body.extend_from_slice(id.as_bytes());
    }
    let compressed = lz4_flex::compress_prepend_size(&body);
    let mut out = Vec::with_capacity(8 + compressed.len());
    out.extend_from_slice(b"ZTB2");
    out.extend_from_slice(&(pairs.len() as u32).to_le_bytes());
    out.extend_from_slice(&compressed);
    out
}

/// Decode a ZTB2 tombstone section.  Returns `None` for the legacy
/// id-only JSON payload (no seq info — cannot be applied safely) or any
/// malformed input.
pub fn decode_tombstones_v2(bytes: &[u8]) -> Option<Vec<(u64, String)>> {
    if bytes.len() < 8 || &bytes[..4] != b"ZTB2" {
        return None;
    }
    let count = u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize;
    let body = lz4_flex::decompress_size_prepended(&bytes[8..]).ok()?;
    let mut out = Vec::with_capacity(count);
    let mut pos = 0usize;
    for _ in 0..count {
        if pos + 10 > body.len() {
            return None;
        }
        let seq = u64::from_le_bytes(body[pos..pos + 8].try_into().ok()?);
        pos += 8;
        let id_len = u16::from_le_bytes(body[pos..pos + 2].try_into().ok()?) as usize;
        pos += 2;
        if pos + id_len > body.len() {
            return None;
        }
        let id = std::str::from_utf8(&body[pos..pos + id_len])
            .ok()?
            .to_string();
        pos += id_len;
        out.push((seq, id));
    }
    Some(out)
}

// ── SegmentHeader ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct SegmentHeader {
    pub format_version: u16,
    pub schema_version: u32,
    pub doc_count: u64,
    pub min_seq_no: SeqNo,
    pub max_seq_no: SeqNo,
    pub created_at_ms: u64,
    pub flags: u16,
    pub checksum_algo: u8,
}

impl SegmentHeader {
    fn write_to(&self, w: &mut impl Write) -> io::Result<()> {
        w.write_all(SEG_MAGIC)?;
        w.write_u16::<LittleEndian>(self.format_version)?;
        w.write_u32::<LittleEndian>(self.schema_version)?;
        w.write_u64::<LittleEndian>(self.doc_count)?;
        w.write_u64::<LittleEndian>(self.min_seq_no)?;
        w.write_u64::<LittleEndian>(self.max_seq_no)?;
        w.write_u64::<LittleEndian>(self.created_at_ms)?;
        w.write_u16::<LittleEndian>(self.flags)?;
        w.write_u8(self.checksum_algo)?;
        // Padding: magic(4)+ver(2)+schema_ver(4)+doc_count(8)+min_seq(8)+max_seq(8)
        //          +created_at(8)+flags(2)+checksum_algo(1) = 45 bytes → need 19 more for 64
        w.write_all(&[0u8; 19])?;
        Ok(())
    }

    fn read_from(data: &[u8]) -> Result<Self> {
        use std::io::Cursor;
        let mut r = Cursor::new(data);

        let mut magic = [0u8; 4];
        r.read_exact(&mut magic)?;
        if &magic != SEG_MAGIC {
            return Err(StorageError::InvalidMagic {
                expected: SEG_MAGIC,
                actual: magic.to_vec(),
            });
        }

        let format_version = r.read_u16::<LittleEndian>()?;
        if format_version != FORMAT_VERSION {
            return Err(StorageError::UnsupportedVersion(format_version));
        }

        let schema_version = r.read_u32::<LittleEndian>()?;
        let doc_count = r.read_u64::<LittleEndian>()?;
        let min_seq_no = r.read_u64::<LittleEndian>()?;
        let max_seq_no = r.read_u64::<LittleEndian>()?;
        let created_at_ms = r.read_u64::<LittleEndian>()?;
        let flags = r.read_u16::<LittleEndian>()?;
        let checksum_algo = r.read_u8()?;

        Ok(Self {
            format_version,
            schema_version,
            doc_count,
            min_seq_no,
            max_seq_no,
            created_at_ms,
            flags,
            checksum_algo,
        })
    }
}

// ── SectionEntry ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct SectionEntry {
    section_type: SectionType,
    offset: u64,
    length: u64,
    crc32c: u32,
}

impl SectionEntry {
    fn write_to(&self, w: &mut impl Write) -> io::Result<()> {
        w.write_u8(self.section_type as u8)?;
        w.write_u64::<LittleEndian>(self.offset)?;
        w.write_u64::<LittleEndian>(self.length)?;
        w.write_u32::<LittleEndian>(self.crc32c)?;
        w.write_u32::<LittleEndian>(0)?; // reserved
        Ok(())
    }

    fn read_from(r: &mut impl io::Read) -> io::Result<Self> {
        let t = r.read_u8()?;
        let offset = r.read_u64::<LittleEndian>()?;
        let length = r.read_u64::<LittleEndian>()?;
        let crc32c = r.read_u32::<LittleEndian>()?;
        let _reserved = r.read_u32::<LittleEndian>()?;
        Ok(Self {
            section_type: SectionType::from_u8(t),
            offset,
            length,
            crc32c,
        })
    }
}

// ── SegmentMeta ───────────────────────────────────────────────────────────────

/// Lightweight metadata kept in memory for a segment.
///
/// ## Upgrade hygiene (RC4 W3 #10)
///
/// This struct is serialized into the on-disk `snapshot.json` manifest that
/// makes flushed segments discoverable on restart. To keep that manifest
/// forward/backward compatible across xerj versions, every *descriptive*
/// field carries `#[serde(default)]` so that a newer field added in a later
/// release does not break an older snapshot open, and an older snapshot
/// missing a field written by a newer release still loads (the field takes
/// its default). serde already ignores unknown fields, so the reverse
/// direction (older binary, newer manifest) works too.
///
/// The identity/locator fields (`id`, `seg_path`) are deliberately left
/// REQUIRED: a segment entry that lacks them is meaningless, so a manifest
/// missing them is treated as corruption (deserialization fails) rather than
/// silently loading a broken entry.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SegmentMeta {
    pub id: SegmentId,
    #[serde(default)]
    pub doc_count: u64,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub min_seq_no: SeqNo,
    #[serde(default)]
    pub max_seq_no: SeqNo,
    #[serde(default)]
    pub created_at_ms: u64,
    #[serde(default)]
    pub has_tombstones: bool,
    /// Relative path of the `.seg` file from the index root.
    pub seg_path: String,
    /// Relative path of the `.sidx` file from the index root.
    #[serde(default)]
    pub sidx_path: String,
}

// ── SkipIndex ────────────────────────────────────────────────────────────────

/// Magic that opens a document-id skip index.
///
/// A side-car without it is the 16-byte stub an earlier build wrote, and
/// decodes as "no index" rather than as corruption.
const SIDX_MAGIC: [u8; 4] = *b"XSDX";
/// `.sidx` layout this build writes: a table of `(id hash, ordinal)` records
/// sorted by hash, which a point read binary-searches in place.
///
/// Version 2 stored the ids themselves, variable length, so answering "where
/// is this id" meant decoding the whole file: a 63 MB side-car and a few
/// hundred milliseconds of allocation per point read on a half-million-doc
/// segment. The records are fixed width, so a lookup is about twenty seeks and
/// never allocates.
const SIDX_FORMAT_VERSION: u16 = 3;
/// The id table version 2 wrote. Still decoded, for a store an older build
/// left behind; nothing writes it.
const SIDX_ID_TABLE_VERSION: u16 = 2;
/// One record of the sorted table: FNV-1a 64 of the id, then the ordinal.
const SIDX_RECORD_LEN: usize = 8 + 4;
/// `magic` + `format_version` + `flags` + `stored_offset` + `doc_count`.
const SIDX_HEADER_LEN: usize = 4 + 2 + 2 + 8 + 8;
/// Smallest a version-2 entry encodes to: `id_len` + `ordinal`, an empty id.
const SIDX_MIN_ENTRY_LEN: u64 = 4 + 8;

/// A segment's `.sidx` side-car while it is being built:
/// `doc_id -> segment-local ordinal`.
///
/// Entries ascend by id and hold each id once — of several copies of an id in
/// one segment the highest ordinal survives, which is the newest copy because
/// ordinals follow write order.  [`SkipIndex::encode`] folds them into the
/// sorted `(id hash, ordinal)` records the file actually holds; reading one
/// back is [`StoredSkipIndex`], which never decodes the entries.
///
/// Built by [`SegmentWriter::finish`] from the index set with
/// [`SegmentWriter::set_doc_index`], and read by a shard's point-read path.
/// The file is advisory: a missing, older or unreadable side-car only costs
/// the scan that this index was added to remove.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkipIndex {
    stored_offset: u64,
    entries: Vec<(String, u32)>,
}

impl SkipIndex {
    /// Build an index over `entries`, sorting by id and keeping the highest
    /// ordinal of each id.
    #[must_use]
    pub fn new(stored_offset: u64, entries: impl IntoIterator<Item = (String, u32)>) -> Self {
        let mut sorted: Vec<(String, u32)> = entries.into_iter().collect();
        // Stable sort by id, then keep the last of a run: `ordinal` ascends
        // with write order, so the last entry of a run is the newest copy.
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        sorted.dedup_by(|later, earlier| {
            let same_id = later.0 == earlier.0;
            if same_id {
                earlier.1 = earlier.1.max(later.1);
            }
            same_id
        });
        Self {
            stored_offset,
            entries: sorted,
        }
    }

    /// Read the side-car at `path`.
    ///
    /// `Ok(None)` when the file is absent, was written by a build older than
    /// this layout, or records a format version this build does not decode:
    /// none of those is an error, because the caller can still scan.
    pub fn open(path: impl AsRef<Path>) -> Result<Option<Self>> {
        match std::fs::read(path.as_ref()) {
            Ok(bytes) => Self::decode(&bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Decode a version-2 side-car already in memory. Same `None` policy as
    /// [`SkipIndex::open`]; a file that claims that layout but is truncated or
    /// out of order is an error.
    ///
    /// A side-car this build wrote carries hashes, not ids, and decodes as
    /// `None` here: [`StoredSkipIndex`] searches it without decoding it.
    pub fn decode(bytes: &[u8]) -> Result<Option<Self>> {
        if !bytes.starts_with(&SIDX_MAGIC) {
            return Ok(None);
        }
        let corrupt = |reason: String| StorageError::CorruptSection {
            section: "sidx",
            reason,
        };
        let mut cursor = io::Cursor::new(&bytes[SIDX_MAGIC.len()..]);
        let version = cursor
            .read_u16::<LittleEndian>()
            .map_err(|error| corrupt(format!("format version unreadable: {error}")))?;
        if version != SIDX_ID_TABLE_VERSION {
            return Ok(None);
        }
        let _flags = cursor
            .read_u16::<LittleEndian>()
            .map_err(|error| corrupt(format!("flags unreadable: {error}")))?;
        let stored_offset = read_sidx_u64(&mut cursor, "stored offset")?;
        let count = read_sidx_u64(&mut cursor, "doc count")?;
        // An entry needs at least `id_len` + `ordinal`; a count that cannot fit
        // in the remaining bytes is a corrupt file, not an allocation request.
        let remaining = bytes.len().saturating_sub(SIDX_HEADER_LEN) as u64;
        if count > remaining / SIDX_MIN_ENTRY_LEN {
            return Err(corrupt(format!(
                "doc count {count} cannot fit in {remaining} bytes"
            )));
        }
        let mut entries = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let id_len = cursor
                .read_u32::<LittleEndian>()
                .map_err(|error| corrupt(format!("entry id length unreadable: {error}")))?;
            let mut id = vec![0u8; id_len as usize];
            cursor
                .read_exact(&mut id)
                .map_err(|error| corrupt(format!("entry id truncated: {error}")))?;
            let id = String::from_utf8(id)
                .map_err(|error| corrupt(format!("entry id is not UTF-8: {error}")))?;
            let ordinal = read_sidx_u64(&mut cursor, "entry ordinal")?;
            if ordinal > u64::from(u32::MAX) {
                return Err(corrupt(format!("ordinal {ordinal} does not fit u32")));
            }
            entries.push((id, ordinal as u32));
        }
        if entries.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
            return Err(corrupt(
                "entries are not strictly ascending by id".to_owned(),
            ));
        }
        Ok(Some(Self {
            stored_offset,
            entries,
        }))
    }

    /// Encode to the `.sidx` byte layout: `(id hash, ordinal)` records,
    /// ascending by hash.
    ///
    /// The ids themselves are not written. A reader never needed them - it
    /// has the id it is looking for and only wants the ordinal - and dropping
    /// them is what makes the file small and a lookup one binary search.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut records: Vec<(u64, u32)> = self
            .entries
            .iter()
            .map(|(id, ordinal)| (sidx_id_hash(id), *ordinal))
            .collect();
        records.sort_unstable();
        // Two ids that hash alike collapse to one record; the ordinal of the
        // newest copy wins, as it does for a repeated id.
        records.dedup_by(|later, earlier| {
            let same = later.0 == earlier.0;
            if same {
                earlier.1 = earlier.1.max(later.1);
            }
            same
        });
        let mut buf = Vec::with_capacity(SIDX_HEADER_LEN + records.len() * SIDX_RECORD_LEN);
        buf.extend_from_slice(&SIDX_MAGIC);
        // `write` to a `Vec` cannot fail.
        let _ = buf.write_u16::<LittleEndian>(SIDX_FORMAT_VERSION);
        let _ = buf.write_u16::<LittleEndian>(0);
        let _ = buf.write_u64::<LittleEndian>(self.stored_offset);
        let _ = buf.write_u64::<LittleEndian>(records.len() as u64);
        for (hash, ordinal) in records {
            let _ = buf.write_u64::<LittleEndian>(hash);
            let _ = buf.write_u32::<LittleEndian>(ordinal);
        }
        buf
    }

    /// Segment-local ordinal of `id`, if the index holds it.
    #[must_use]
    pub fn lookup(&self, id: &str) -> Option<u32> {
        self.entries
            .binary_search_by(|(candidate, _)| candidate.as_str().cmp(id))
            .ok()
            .map(|position| self.entries[position].1)
    }

    /// `(doc_id, ordinal)` pairs, ascending by id.
    #[must_use]
    pub fn entries(&self) -> &[(String, u32)] {
        &self.entries
    }

    /// Number of ids the index holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// `true` when the index holds no ids.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Offset of the `Stored` section inside the `.seg` file.
    #[must_use]
    pub fn stored_offset(&self) -> u64 {
        self.stored_offset
    }
}

/// A `.sidx` file as it sits on disk, searched without decoding it.
///
/// Holds the header and the record count, nothing else, so opening one is a
/// single 24-byte read per segment rather than a parse of the whole side-car.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoredSkipIndex {
    stored_offset: u64,
    count: u64,
}

impl StoredSkipIndex {
    /// Read the header of the side-car at `path`.
    ///
    /// `Ok(None)` when the file is absent, shorter than a header, or in a
    /// layout this build does not search - all of which only cost the caller
    /// the scan this index was added to remove.
    pub fn open(path: impl AsRef<Path>) -> Result<Option<Self>> {
        let mut file = match File::open(path.as_ref()) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut header = [0u8; SIDX_HEADER_LEN];
        match file.read_exact(&mut header) {
            Ok(()) => Self::from_header(&header),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Decode a header already in memory.
    pub fn from_header(header: &[u8]) -> Result<Option<Self>> {
        if !header.starts_with(&SIDX_MAGIC) {
            return Ok(None);
        }
        let corrupt = |reason: String| StorageError::CorruptSection {
            section: "sidx",
            reason,
        };
        let mut cursor = io::Cursor::new(&header[SIDX_MAGIC.len()..]);
        let version = cursor
            .read_u16::<LittleEndian>()
            .map_err(|error| corrupt(format!("format version unreadable: {error}")))?;
        if version != SIDX_FORMAT_VERSION {
            return Ok(None);
        }
        let _flags = cursor
            .read_u16::<LittleEndian>()
            .map_err(|error| corrupt(format!("flags unreadable: {error}")))?;
        let stored_offset = read_sidx_u64(&mut cursor, "stored offset")?;
        let count = read_sidx_u64(&mut cursor, "doc count")?;
        Ok(Some(Self {
            stored_offset,
            count,
        }))
    }

    /// Segment-local ordinal whose id hashes to `id`'s, if the table holds it.
    ///
    /// The caller still compares the document it finds with the id it wanted:
    /// a hash collision lands on a record, not on the right document.
    pub fn lookup(&self, file: &mut File, id: &str) -> Option<u32> {
        let target = sidx_id_hash(id);
        let mut record = [0u8; SIDX_RECORD_LEN];
        let (mut low, mut high) = (0u64, self.count);
        while low < high {
            let middle = low + (high - low) / 2;
            let offset = SIDX_HEADER_LEN as u64 + middle * SIDX_RECORD_LEN as u64;
            file.seek(io::SeekFrom::Start(offset)).ok()?;
            file.read_exact(&mut record).ok()?;
            let hash = u64::from_le_bytes(record[..8].try_into().ok()?);
            let ordinal = u32::from_le_bytes(record[8..].try_into().ok()?);
            match hash.cmp(&target) {
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
                std::cmp::Ordering::Equal => return Some(ordinal),
            }
        }
        None
    }

    /// Ordinal of `id` in the side-car at `path`, `None` when there is none.
    ///
    /// A file in this layout is searched in place. Anything else - the
    /// version-2 id table an older build wrote, a 16-byte stub, no file - goes
    /// to [`SkipIndex::open`], which at worst decodes the old table and at
    /// best reports "no index" without reading a page.
    #[must_use]
    pub fn lookup_in_path(path: impl AsRef<Path>, id: &str) -> Option<u32> {
        let path = path.as_ref();
        if let Ok(Some(index)) = Self::open(path) {
            let mut file = File::open(path).ok()?;
            return index.lookup(&mut file, id);
        }
        SkipIndex::open(path)
            .ok()
            .flatten()
            .and_then(|index| index.lookup(id))
    }

    /// Number of records the table holds.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.count
    }

    /// `true` when the table holds no records.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Offset of the `Stored` section inside the `.seg` file.
    #[must_use]
    pub fn stored_offset(&self) -> u64 {
        self.stored_offset
    }
}

/// 64-bit FNV-1a of a doc id: the key the side-car records are sorted by.
///
/// Not a hash map key - the table is a sorted array - so only equality and
/// order matter, and both are stable across runs and platforms.
fn sidx_id_hash(id: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn read_sidx_u64(cursor: &mut io::Cursor<&[u8]>, what: &str) -> Result<u64> {
    cursor
        .read_u64::<LittleEndian>()
        .map_err(|error| StorageError::CorruptSection {
            section: "sidx",
            reason: format!("{what} unreadable: {error}"),
        })
}

// ── SegmentWriter ─────────────────────────────────────────────────────────────

/// Builds a segment incrementally and writes `.seg` + `.sidx` atomically.
///
/// ## Usage
///
/// ```rust,no_run
/// # use codel::storage::segment::{SegmentWriter, SectionType};
/// # let dir: std::path::PathBuf = "/tmp/idx".into();
/// let mut w = SegmentWriter::new(&dir, 0, 0, 1).unwrap();
/// w.add_section(SectionType::Stored, b"{\"title\":\"hello\"}").unwrap();
/// let meta = w.finish(1 /* doc_count */, 1 /* min_seq */, 1 /* max_seq */).unwrap();
/// ```
pub struct SegmentWriter {
    dir: PathBuf,
    id: SegmentId,
    schema_version: u32,
    sections: Vec<(SectionType, Vec<u8>)>,
    created_at_ms: u64,
    /// `doc_id -> ordinal` rows for the `.sidx` side-car.
    doc_index: Vec<(String, u32)>,
}

impl SegmentWriter {
    /// Create a new writer that will produce files in `dir`.
    pub fn new(
        dir: impl AsRef<Path>,
        schema_version: u32,
        _generation: u64,
        _shard: u32,
    ) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        let created_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        Ok(Self {
            dir,
            id: new_segment_id(),
            schema_version,
            sections: Vec::new(),
            created_at_ms,
            doc_index: Vec::new(),
        })
    }

    /// Add a named section with raw bytes.
    pub fn add_section(&mut self, kind: SectionType, data: impl AsRef<[u8]>) -> Result<()> {
        self.sections.push((kind, data.as_ref().to_vec()));
        Ok(())
    }

    /// Record `doc_id -> ordinal` rows in the `.sidx` side-car.
    ///
    /// Ordinals are segment-local and follow the order the rows were added to
    /// the `Stored` section. Entries naming an ordinal at or past the
    /// `doc_count` given to [`SegmentWriter::finish`] are dropped there, so a
    /// drifted row count can only make a lookup miss, never answer with a row
    /// that is not the document's.
    pub fn set_doc_index(&mut self, entries: impl IntoIterator<Item = (String, u32)>) {
        self.doc_index = entries.into_iter().collect();
    }

    /// Finalise, write, and return metadata.
    ///
    /// Files are written to tmp paths then `rename`d so crashes leave no
    /// partial state.
    #[instrument(skip(self), fields(id = %self.id, doc_count, min_seq_no, max_seq_no))]
    pub fn finish(
        &self,
        doc_count: u64,
        min_seq_no: SeqNo,
        max_seq_no: SeqNo,
    ) -> Result<SegmentMeta> {
        let has_tombstones = self
            .sections
            .iter()
            .any(|(t, _)| *t == SectionType::Tombstones);
        let flags: u16 = if has_tombstones { 0x0001 } else { 0x0000 };

        let header = SegmentHeader {
            format_version: FORMAT_VERSION,
            schema_version: self.schema_version,
            doc_count,
            min_seq_no,
            max_seq_no,
            created_at_ms: self.created_at_ms,
            flags,
            checksum_algo: 0, // crc32c
        };

        // Build the section data buffer and section table
        let mut section_data: Vec<u8> = Vec::new();
        let mut section_entries: Vec<SectionEntry> = Vec::with_capacity(self.sections.len());

        // Section data starts after: header(64) + section_table_len(4) + N*25
        // We'll fix up the offset after we know N
        let section_table_len_bytes = 4u64 + self.sections.len() as u64 * SECTION_ENTRY_LEN;
        let data_start = HEADER_LEN + section_table_len_bytes;

        let mut cursor = data_start;
        for (kind, data) in &self.sections {
            let mut hasher = Crc32Hasher::new();
            hasher.update(data);
            let crc = hasher.finalize();
            section_entries.push(SectionEntry {
                section_type: *kind,
                offset: cursor,
                length: data.len() as u64,
                crc32c: crc,
            });
            section_data.extend_from_slice(data);
            cursor += data.len() as u64;
        }

        // Compute where the section table itself will sit (right after header)
        let section_table_offset = HEADER_LEN;
        let section_data_start = data_start;
        let _ = section_data_start; // used in offset calculation above

        // Compute footer position
        let _footer_offset = data_start + section_data.len() as u64;

        // Now assemble the full file in memory for CRC
        let mut buf: Vec<u8> = Vec::new();
        header.write_to(&mut buf)?;

        // Section table: count(u32) + entries
        let mut section_table_buf: Vec<u8> = Vec::new();
        section_table_buf.write_u32::<LittleEndian>(self.sections.len() as u32)?;
        for entry in &section_entries {
            entry.write_to(&mut section_table_buf)?;
        }
        buf.extend_from_slice(&section_table_buf);
        buf.extend_from_slice(&section_data);

        // Total CRC32C over everything except footer
        let mut total_hasher = Crc32Hasher::new();
        total_hasher.update(&buf);
        let total_crc = total_hasher.finalize();

        // Write footer (32 bytes)
        buf.write_u64::<LittleEndian>(section_table_offset)?;
        buf.write_u32::<LittleEndian>(total_crc)?;
        buf.write_all(&[0u8; 16])?; // padding
        buf.write_all(SEG_MAGIC_END)?;

        // Write .seg file
        let seg_filename = format!("{}.seg", self.id);
        let seg_path = self.dir.join(&seg_filename);
        let seg_tmp = seg_path.with_extension("tmp");
        let seg_file = {
            let mut f = File::create(&seg_tmp)?;
            f.write_all(&buf)?;
            f
        };

        // Write .sidx side-car: `(id hash, ordinal)` records sorted by hash,
        // so a point read binary-searches the fixed-width records instead of
        // decoding the segment's identity columns to find a row. The file
        // stays advisory — `SegmentReader` addresses sections through the
        // in-file section table — so a reader that finds it missing or in an
        // older layout scans and answers the same (see the module-level
        // ".sidx file layout" note).
        let sidx_filename = format!("{}.sidx", self.id);
        let sidx_path = self.dir.join(&sidx_filename);
        // Not `with_extension("tmp")`: that is `<id>.tmp`, the name the
        // `.seg` temp still holds until both are synced and renamed.
        let sidx_tmp = self.dir.join(format!("{}.sidx.tmp", self.id));
        let sidx = SkipIndex::new(
            section_entries
                .iter()
                .find(|entry| entry.section_type == SectionType::Stored)
                .map_or(0, |entry| entry.offset),
            self.doc_index
                .iter()
                .filter(|(_, ordinal)| u64::from(*ordinal) < doc_count)
                .cloned(),
        );
        {
            let mut f = BufWriter::new(File::create(&sidx_tmp)?);
            f.write_all(&sidx.encode())?;
            f.flush()?;
            let sidx_file = f.into_inner().map_err(|e| e.into_error())?;
            // #3324: sync both temps at once. Two concurrent fsyncs on ext4
            // join one journal commit; back to back they waited for two, and
            // the flush finalize holds its gate permit across both. Both are
            // still durable before either rename.
            // #1122: a helper the OS refuses (or a std scoped spawn whose
            // child panics on signal-stack ENOMEM, which aborts the node)
            // must not take the flush down. `map_on_threads_with` syncs the
            // `.sidx` on the calling thread instead; both are still durable
            // before either rename. Not gated on the memory watermark: a
            // flush is how the node sheds memory.
            sync_files_concurrently(
                &crate::storage::thread_spawn::StdScopedSpawn,
                &[&seg_file, &sidx_file],
            )?;
        }
        std::fs::rename(&seg_tmp, &seg_path)?;
        std::fs::rename(&sidx_tmp, &sidx_path)?;

        // RC4 W1 #10 — make the renames themselves power-loss durable.
        // The file CONTENTS were fsynced above, but a rename only becomes
        // durable when the parent directory is fsynced; without this a
        // power loss could leave a fully-written segment invisible in the
        // directory while the WAL entries it covers were already pruned.
        crate::storage::fsync_dir(&self.dir)?;

        debug!(id = %self.id, size = buf.len(), doc_count, "segment written");

        Ok(SegmentMeta {
            id: self.id.clone(),
            doc_count,
            size_bytes: buf.len() as u64,
            min_seq_no,
            max_seq_no,
            created_at_ms: self.created_at_ms,
            has_tombstones,
            seg_path: seg_filename,
            sidx_path: sidx_filename,
        })
    }
}

// ── SegmentReader ─────────────────────────────────────────────────────────────

/// Segment reader.
///
/// Unlike upstream xerj this reads the file into one heap buffer instead of
/// `mmap`-ing it: `Mmap::map` is an `unsafe` fn and codel forbids unsafe code
/// crate-wide. The bytes are validated once at open (whole-file CRC32C), and a
/// section is handed out as a slice of that buffer.
pub struct SegmentReader {
    bytes: Arc<[u8]>,
    header: SegmentHeader,
    sections: Vec<SectionEntry>,
}

impl SegmentReader {
    /// Open the `.seg` file at `path` and validate the header + footer.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let bytes: Arc<[u8]> = Arc::from(std::fs::read(path.as_ref())?);
        Self::from_bytes(bytes)
    }

    /// The validated segment bytes, for a caller that caches one load.
    pub fn bytes_arc(&self) -> &Arc<[u8]> {
        &self.bytes
    }

    pub fn from_bytes(bytes: Arc<[u8]>) -> Result<Self> {
        let data = &bytes[..];
        if data.len() < (HEADER_LEN + FOOTER_LEN) as usize {
            return Err(StorageError::WalCorrupt(0, "segment file too small".into()));
        }

        // Validate footer magic
        let footer_start = data.len() - FOOTER_LEN as usize;
        let magic_end_offset = data.len() - 4;
        if &data[magic_end_offset..] != SEG_MAGIC_END {
            return Err(StorageError::InvalidMagic {
                expected: SEG_MAGIC_END,
                actual: data[magic_end_offset..].to_vec(),
            });
        }

        // Read footer
        let mut footer_cur = std::io::Cursor::new(&data[footer_start..]);
        let section_table_offset = footer_cur.read_u64::<LittleEndian>()?;
        let stored_total_crc = footer_cur.read_u32::<LittleEndian>()?;

        // Verify total CRC (everything except footer)
        let mut hasher = Crc32Hasher::new();
        hasher.update(&data[..footer_start]);
        let computed_crc = hasher.finalize();
        if stored_total_crc != computed_crc {
            return Err(StorageError::ChecksumMismatch {
                expected: stored_total_crc,
                actual: computed_crc,
            });
        }

        // Parse header
        let header = SegmentHeader::read_from(&data[..HEADER_LEN as usize])?;

        // Parse section table
        let st_start = section_table_offset as usize;
        let mut st_cur = std::io::Cursor::new(&data[st_start..]);
        let section_count = st_cur.read_u32::<LittleEndian>()? as usize;
        let mut sections = Vec::with_capacity(section_count);
        for _ in 0..section_count {
            sections.push(SectionEntry::read_from(&mut st_cur)?);
        }

        Ok(Self {
            bytes,
            header,
            sections,
        })
    }

    /// Return the segment header.
    pub fn header(&self) -> &SegmentHeader {
        &self.header
    }

    /// Return the raw bytes of a section, or `None` if that section type is
    /// not present in this segment.
    ///
    /// M5.20 — section CRC is NO LONGER re-validated on every call.
    /// The whole-file CRC is validated once at open time (in
    /// `from_bytes`); individual section CRCs were verifying the same
    /// immutable bytes on every query, which was a significant share
    /// of CPU time on concurrent-search benchmarks (197 segments ×
    /// ~500 KB stored = ~100 MB of CRC32 per query, 50 ms per query
    /// just in checksum work).  If you want strict per-section CRC
    /// checking, use `section_checked` below.
    pub fn section(&self, kind: SectionType) -> Result<Option<&[u8]>> {
        let entry = match self.sections.iter().find(|e| e.section_type == kind) {
            Some(e) => e,
            None => return Ok(None),
        };
        let start = entry.offset as usize;
        let end = start + entry.length as usize;
        Ok(Some(&self.bytes[start..end]))
    }

    /// Same as `section()` but re-validates the per-section CRC on
    /// every call.  Useful for `fsck`-style integrity checks; the
    /// fast path uses `section()` which relies on the open-time
    /// whole-file CRC.
    pub fn section_checked(&self, kind: SectionType) -> Result<Option<&[u8]>> {
        let entry = match self.sections.iter().find(|e| e.section_type == kind) {
            Some(e) => e,
            None => return Ok(None),
        };
        let start = entry.offset as usize;
        let end = start + entry.length as usize;
        let slice = &self.bytes[start..end];
        let mut hasher = Crc32Hasher::new();
        hasher.update(slice);
        let crc = hasher.finalize();
        if crc != entry.crc32c {
            return Err(StorageError::ChecksumMismatch {
                expected: entry.crc32c,
                actual: crc,
            });
        }
        Ok(Some(slice))
    }

    /// List all section types present in this segment.
    pub fn section_types(&self) -> Vec<SectionType> {
        self.sections.iter().map(|e| e.section_type).collect()
    }
}

/// `sync_all` every file, the first on the calling thread and the rest
/// concurrently on helper threads (#3324: two concurrent fsyncs on ext4 join
/// one journal commit). A helper that cannot be started syncs on the
/// calling thread (#1122). Returns the first error in file order.
fn sync_files_concurrently<S>(spawner: &S, files: &[&File]) -> std::io::Result<()>
where
    S: crate::storage::thread_spawn::ScopedSpawn + ?Sized,
{
    crate::storage::thread_spawn::sync_files_with(spawner, files)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// Refuses every helper thread, as `pthread_create` does at the thread
    /// limit.
    struct RefuseAllSpawns;

    impl crate::storage::thread_spawn::ScopedSpawn for RefuseAllSpawns {
        fn spawn<'scope, 'env: 'scope, F>(
            &self,
            _scope: &'scope std::thread::Scope<'scope, 'env>,
            _name: &str,
            job: F,
        ) -> std::io::Result<std::thread::ScopedJoinHandle<'scope, ()>>
        where
            F: FnOnce() + Send + 'scope,
        {
            drop(job);
            Err(std::io::Error::from_raw_os_error(11))
        }
    }

    /// #1122: the `.seg` + `.sidx` sync must not need a second thread. With
    /// the helper refused both files are synced on the calling thread.
    #[test]
    fn segment_sync_with_the_helper_refused_syncs_both_files_inline() {
        let dir = tempfile::tempdir().unwrap();
        let a = File::create(dir.path().join("a.seg.tmp")).unwrap();
        let b = File::create(dir.path().join("a.sidx.tmp")).unwrap();
        sync_files_concurrently(&RefuseAllSpawns, &[&a, &b])
            .expect("a refused helper degrades to an inline sync");
        sync_files_concurrently(&crate::storage::thread_spawn::StdScopedSpawn, &[&a, &b])
            .expect("the concurrent path still works");
    }

    #[test]
    fn write_and_read_segment() {
        let dir = tempfile::tempdir().unwrap();

        let mut writer = SegmentWriter::new(dir.path(), 1, 0, 0).unwrap();
        let stored_data = b"{\"title\":\"hello xerj\"}";
        writer
            .add_section(SectionType::Stored, stored_data)
            .unwrap();
        writer
            .add_section(SectionType::Schema, b"{\"fields\":{}}")
            .unwrap();

        let meta = writer.finish(1, 10, 10).unwrap();
        assert_eq!(meta.doc_count, 1);
        assert!(!meta.has_tombstones);

        let seg_path = dir.path().join(&meta.seg_path);
        let reader = SegmentReader::open(&seg_path).unwrap();

        assert_eq!(reader.header().doc_count, 1);
        assert_eq!(reader.header().min_seq_no, 10);

        let stored = reader.section(SectionType::Stored).unwrap().unwrap();
        assert_eq!(stored, stored_data);

        let schema = reader.section(SectionType::Schema).unwrap().unwrap();
        assert_eq!(schema, b"{\"fields\":{}}");

        // Missing section returns None
        assert!(reader.section(SectionType::Fts).unwrap().is_none());
    }

    #[test]
    fn segment_with_tombstones_sets_flag() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = SegmentWriter::new(dir.path(), 1, 0, 0).unwrap();
        writer
            .add_section(SectionType::Tombstones, [0xFFu8; 4])
            .unwrap();
        let meta = writer.finish(10, 1, 10).unwrap();
        assert!(meta.has_tombstones);

        let reader = SegmentReader::open(dir.path().join(&meta.seg_path)).unwrap();
        assert_ne!(reader.header().flags & 0x0001, 0);
    }

    #[test]
    fn crc_mismatch_detected() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = SegmentWriter::new(dir.path(), 1, 0, 0).unwrap();
        writer.add_section(SectionType::Stored, b"data").unwrap();
        let meta = writer.finish(1, 1, 1).unwrap();

        // Corrupt the file
        let seg_path = dir.path().join(&meta.seg_path);
        let mut content = std::fs::read(&seg_path).unwrap();
        let mid = content.len() / 2;
        content[mid] ^= 0xFF;
        std::fs::write(&seg_path, &content).unwrap();

        let result = SegmentReader::open(&seg_path);
        assert!(matches!(result, Err(StorageError::ChecksumMismatch { .. })));
    }

    #[test]
    fn section_types_listed() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = SegmentWriter::new(dir.path(), 1, 0, 0).unwrap();
        writer.add_section(SectionType::Stored, b"s").unwrap();
        writer.add_section(SectionType::Fts, b"f").unwrap();
        let meta = writer.finish(1, 1, 1).unwrap();

        let reader = SegmentReader::open(dir.path().join(&meta.seg_path)).unwrap();
        let types = reader.section_types();
        assert!(types.contains(&SectionType::Stored));
        assert!(types.contains(&SectionType::Fts));
        assert!(!types.contains(&SectionType::Vectors));
    }

    /// The `.sidx` side-car answers `doc_id -> ordinal`, so the shard's point
    /// read can jump at a row instead of scanning the identity columns — and
    /// it answers from fixed-width records, so the ids never reach the disk.
    #[test]
    fn the_skip_index_answers_a_point_lookup_without_storing_the_ids() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = SegmentWriter::new(dir.path(), 1, 0, 0).unwrap();
        writer
            .add_section(SectionType::Stored, b"stored section bytes")
            .unwrap();
        writer.add_section(SectionType::Fts, b"postings").unwrap();
        // Deliberately unsorted: `finish` writes the table ascending by id.
        writer.set_doc_index(vec![
            ("c".to_owned(), 2),
            ("a".to_owned(), 0),
            ("b".to_owned(), 1),
        ]);
        let meta = writer.finish(3, 1, 3).unwrap();

        let sidx_path = dir.path().join(&meta.sidx_path);
        let index = StoredSkipIndex::open(&sidx_path)
            .unwrap()
            .expect("finish() must emit a document-id skip index");
        assert_eq!(index.len(), 3);
        assert_eq!(
            std::fs::metadata(&sidx_path).unwrap().len() as usize,
            SIDX_HEADER_LEN + 3 * SIDX_RECORD_LEN,
            "the file holds a header and one record per id, no id bytes"
        );
        let mut file = File::open(&sidx_path).unwrap();
        for (id, ordinal) in [("a", 0), ("b", 1), ("c", 2)] {
            assert_eq!(index.lookup(&mut file, id), Some(ordinal), "id {id}");
        }
        assert_eq!(index.lookup(&mut file, "absent"), None);
        assert!(
            index.stored_offset() > 0,
            "the index records where the Stored section starts, got {}",
            index.stored_offset()
        );
    }

    /// Of several copies of one id in one segment the highest ordinal wins,
    /// because ordinals follow write order and the last copy is the newest.
    #[test]
    fn the_skip_index_keeps_the_newest_copy_of_a_repeated_id() {
        let index = SkipIndex::new(0, [("dup".to_owned(), 0), ("dup".to_owned(), 7)]);
        assert_eq!(index.len(), 1);
        assert_eq!(index.lookup("dup"), Some(7));
    }

    /// A row count that drifted can only make a lookup miss; it must never let
    /// the index name a row the segment does not hold.
    #[test]
    fn the_skip_index_drops_an_entry_past_the_doc_count() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = SegmentWriter::new(dir.path(), 1, 0, 0).unwrap();
        writer.add_section(SectionType::Stored, b"x").unwrap();
        writer.set_doc_index(vec![("a".to_owned(), 0), ("b".to_owned(), 9)]);
        let meta = writer.finish(1, 1, 1).unwrap();

        let sidx_path = dir.path().join(&meta.sidx_path);
        assert_eq!(StoredSkipIndex::lookup_in_path(&sidx_path, "a"), Some(0));
        assert_eq!(StoredSkipIndex::lookup_in_path(&sidx_path, "b"), None);
    }

    /// The side-car is advisory: a segment reads back fully without it, and a
    /// missing file is "no index" rather than an error.
    #[test]
    fn a_segment_reads_without_its_skip_index() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = SegmentWriter::new(dir.path(), 1, 0, 0).unwrap();
        let stored_data = b"{\"title\":\"no side-car\"}";
        writer
            .add_section(SectionType::Stored, stored_data)
            .unwrap();
        writer.set_doc_index(vec![("doc-1".to_owned(), 0)]);
        let meta = writer.finish(1, 1, 1).unwrap();

        let sidx_path = dir.path().join(&meta.sidx_path);
        std::fs::remove_file(&sidx_path).unwrap();
        assert_eq!(
            StoredSkipIndex::open(&sidx_path).unwrap(),
            None,
            "a missing side-car is not an error"
        );

        let reader = SegmentReader::open(dir.path().join(&meta.seg_path)).unwrap();
        let stored = reader.section(SectionType::Stored).unwrap().unwrap();
        assert_eq!(
            stored, stored_data,
            "the read path serves stored fields via the section table, not the \
             (absent) .sidx skip index"
        );
    }

    /// A side-car written by an earlier build is the 16-byte
    /// `(0, stored_offset)` stub and has no magic. It decodes as "no index" so
    /// the caller scans; it is not corruption.
    #[test]
    fn a_stub_side_car_from_an_older_build_decodes_as_no_index() {
        let mut stub = Vec::new();
        stub.write_u64::<LittleEndian>(0).unwrap();
        stub.write_u64::<LittleEndian>(1234).unwrap();
        assert_eq!(SkipIndex::decode(&stub).unwrap(), None);
        assert_eq!(SkipIndex::decode(b"").unwrap(), None);
    }

    /// The magic is what claims this layout, so a file that carries it but does
    /// not follow it is corruption, not an old stub.
    #[test]
    fn a_truncated_side_car_with_the_magic_is_corrupt() {
        let index = SkipIndex::new(7, [("a".to_owned(), 0)]);
        let bytes = index.encode();
        let stored = StoredSkipIndex::from_header(&bytes)
            .unwrap()
            .expect("a written side-car carries the current layout");
        assert_eq!(stored.len(), 1);
        assert_eq!(stored.stored_offset(), 7);
        for cut in [4, 12, SIDX_HEADER_LEN - 1] {
            assert!(
                StoredSkipIndex::from_header(&bytes[..cut]).is_err(),
                "a header cut to {cut} bytes must not decode"
            );
        }
        // A record the header claims but the file does not hold reads as a
        // miss: the caller scans, which is the cost this index only removes.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cut.sidx");
        std::fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
        assert_eq!(StoredSkipIndex::lookup_in_path(&path, "a"), None);
    }

    /// A lookup binary-searches the records, so they must ascend by hash: ids
    /// added in any order land sorted, one record per id, newest copy winning.
    #[test]
    fn the_record_table_ascends_by_hash() {
        let index = SkipIndex::new(
            0,
            [
                ("c".to_owned(), 2),
                ("a".to_owned(), 0),
                ("b".to_owned(), 1),
                ("a".to_owned(), 5),
            ],
        );
        let bytes = index.encode();
        let count = u64::from_le_bytes(
            bytes[SIDX_HEADER_LEN - 8..SIDX_HEADER_LEN]
                .try_into()
                .unwrap(),
        );
        assert_eq!(count, 3, "`a` collapsed to one record, its newest copy");
        let hashes: Vec<u64> = bytes[SIDX_HEADER_LEN..]
            .as_chunks::<SIDX_RECORD_LEN>()
            .0
            .iter()
            .map(|record| u64::from_le_bytes(record[..8].try_into().unwrap()))
            .collect();
        assert!(
            hashes.windows(2).all(|pair| pair[0] < pair[1]),
            "records must ascend by hash, got {hashes:?}"
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sorted.sidx");
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(StoredSkipIndex::lookup_in_path(&path, "a"), Some(5));
        assert_eq!(StoredSkipIndex::lookup_in_path(&path, "b"), Some(1));
        assert_eq!(StoredSkipIndex::lookup_in_path(&path, "c"), Some(2));
    }
}
