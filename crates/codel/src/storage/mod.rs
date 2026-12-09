//! Storage engine for the code index, cloned from xerj.
//!
//! ## What is cloned
//!
//! | Module         | Upstream                       | Cloned verbatim? |
//! |----------------|--------------------------------|------------------|
//! | [`segment`]    | `xerj-storage/src/segment.rs`  | format + writer/reader, heap reads instead of `mmap` |
//! | [`version_map`]| `xerj-storage/src/version_map.rs` | yes, minus the `xerj-common` shard-count helper |
//! | [`merge`]      | `xerj-storage/src/merge.rs`    | policy + rate limiter only, the executor stays upstream's |
//! | [`shard`]      | `xerj-storage/src/{index_store,merge}.rs` | semantics only: segments + version map + published snapshot |
//! | [`stored_codec`]| `xerj-storage/src/stored_*`  | every column codec, byte-identical output on both entry points |
//! | [`doc_values`] | `xerj-storage/src/doc_values.rs` | per-field columns and the `.dv` frame, keyed reads instead of `mmap` |
//! | [`wal`]        | `xerj-storage/src/wal.rs`      | frames, torn-frame recovery, the three fsync modes |
//! | [`wal_fsync`]  | `xerj-storage/src/wal_fsync.rs`| the one-process batched scheduler |
//! | [`packed_f32`] | `xerj-common/src/…`            | the `xerj:f32:` vector string codec |
//! | [`lexical_embed`] | `xerj-fts/src/…`            | the lexical half of a hybrid query |
//! | [`thread_spawn`] | `xerj-common/src/…`          | sized worker threads instead of `rayon`'s global pool |
//!
//! ## Design principles (upstream's, kept)
//!
//! - **2 files per segment**: `.seg` (data) + `.sidx` (skip index).
//! - **A `.sidx` that earns its keep**: the side-car holds `(doc_id hash,
//!   ordinal)` records sorted by hash, so a point read binary-searches the
//!   file itself — about twenty 12-byte reads, no decode of the side-car and
//!   no allocation — instead of a scan of the identity columns. It stays
//!   advisory — a missing, older or unreadable side-car only costs the scan it
//!   was added to remove.
//! - **One durability system**: a segment is written to `*.tmp`, fsynced,
//!   renamed, and its parent directory fsynced before it is published.
//! - **Snapshot publication over locks**: a shard publishes an immutable
//!   [`shard::ShardSnapshot`] with one atomic store; readers hold the `Arc`
//!   they resolved and never observe a half-published segment list.
//! - **Version map**: `doc_id -> (seq_no, segment_id)`, so a delete or an
//!   update tombstones every older copy and the newest sequence number wins.
//!
//! ## How codel drives it
//!
//! [`crate::graph_store::GraphStore`] is the first writer: one shard per
//! workspace holds a document per graph node, a document per graph edge, and a
//! manifest document that names the generation and carries a content
//! fingerprint for each of the others. A save appends only the documents whose
//! bytes changed, tombstones the ids that disappeared, and publishes the
//! manifest last, so a build costs the size of the edit instead of the size of
//! the graph. The merge pass a save asks for runs after it returns, on a thread
//! holding the store lock: the generation is complete without the merge, and in
//! the foreground the pass rewrote segments no reader of that generation had
//! asked for yet.
//!
//! ## What this port does not drive
//!
//! - **The WAL.** [`wal`] is a full clone — frame format, torn-frame recovery,
//!   `strict` / `batched` / `none` — but nothing writes to it. Upstream needs a
//!   WAL because a flush batches documents in a memtable that a crash would
//!   lose; [`shard::Shard`] has no memtable, so every append and every delete
//!   is already its own fsynced segment published behind the manifest and an
//!   acked write has nothing to replay. Wiring the WAL in would add a second
//!   durability system over writes that are already durable.
//! - **The object-store backends** (S3 / R2 / MinIO): a shard here is a
//!   directory on the local filesystem.
//! - **The BKD point tree**: numeric ranges are answered from the
//!   [`doc_values`] `Numeric` column instead.
//! - **The merge executor**: [`merge`] ports the policy and the rate limiter;
//!   [`shard::Shard::merge_pass`] runs the rewritten-segment half.

pub mod doc_values;
pub mod lexical_embed;
pub mod merge;
pub mod packed_f32;
pub mod segment;
pub mod shard;
pub mod stored_codec;
pub mod term_index;
pub mod thread_spawn;
pub mod version_map;
pub mod wal;
pub mod wal_fsync;

use thiserror::Error;

/// Sequence number — monotonically increasing, unique within one shard.
pub type SeqNo = u64;

/// Result alias using the storage engine's own error type.
pub type Result<T> = std::result::Result<T, StorageError>;

/// Storage engine failures.
#[derive(Debug, Error)]
pub enum StorageError {
    /// An I/O operation on a segment, its directory or the manifest failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// A CRC32C recorded in a segment disagreed with the bytes on disk.
    #[error("Checksum mismatch (expected {expected:#010x}, got {actual:#010x})")]
    ChecksumMismatch {
        /// Checksum recorded in the file.
        expected: u32,
        /// Checksum computed from the bytes.
        actual: u32,
    },

    /// A file did not start or end with the segment magic.
    #[error("Invalid magic bytes: expected {expected:?}, got {actual:?}")]
    InvalidMagic {
        /// Magic the format requires.
        expected: &'static [u8],
        /// Bytes found in its place.
        actual: Vec<u8>,
    },

    /// The segment (or manifest) format is newer than this build understands.
    #[error("Unsupported format version {0}")]
    UnsupportedVersion(u16),

    /// A segment referenced by the snapshot is not on disk.
    #[error("Segment {0} not found")]
    SegmentNotFound(String),

    /// A record in a segment or manifest could not be decoded.
    #[error("WAL or segment record is corrupt at offset {0}: {1}")]
    WalCorrupt(u64, String),

    /// The shard directory could not be safely opened: its manifest is
    /// unparseable, or it records a newer format than this build understands.
    ///
    /// This is a refuse-to-open error on purpose: reading an unreadable
    /// manifest as "no segments" turns every segment on disk into an orphan,
    /// and the next orphan sweep deletes them.
    #[error("Incompatible or corrupt data directory: {0}")]
    IncompatibleDataDir(String),

    /// The version map refused an optimistic-concurrency write.
    #[error("Version conflict: doc {doc_id} expected seq {expected}, found {actual}")]
    VersionConflict {
        /// Document the write targeted.
        doc_id: String,
        /// Sequence number the writer required.
        expected: SeqNo,
        /// Sequence number actually recorded.
        actual: SeqNo,
    },

    /// A merge was asked for that cannot run (fewer than two inputs, …).
    #[error("Merge aborted: {0}")]
    MergeAborted(String),

    /// A section payload could not be decoded.
    #[error("Corrupt section {section}: {reason}")]
    CorruptSection {
        /// Section kind whose bytes failed to decode.
        section: &'static str,
        /// What was wrong with them.
        reason: String,
    },

    /// Any other failure a subsystem reports through its own error type.
    ///
    /// The doc-values column store, the stored-field codec and the WAL build
    /// third-party errors (`fst`, `zstd`, `serde_json`) that no variant above
    /// describes. They keep their own error text here rather than being folded
    /// into [`StorageError::CorruptSection`], which would claim the bytes on
    /// disk are bad when they may be fine.
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// `fsync` a directory so a rename inside it is power-loss durable.
///
/// Renames become durable only when the parent directory is synced; without
/// this a power loss can leave a fully written segment invisible while the
/// writes it covers are already reported as acked. Directories cannot be
/// opened for writing on Windows, where renames are durable already.
pub fn fsync_dir(dir: &std::path::Path) -> Result<()> {
    #[cfg(unix)]
    {
        let handle = std::fs::File::open(dir)?;
        handle.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}
