//! Storage engine for the code index, cloned from xerj.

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
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// `fsync` a directory so a rename inside it is power-loss durable.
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
