//! Segment merging: size-tiered strategy, tombstone purge, rate-limited I/O.
//!
//! ## Design
//!
//! Merging consolidates several small segments into one larger segment.  This:
//!
//! - Reduces the number of files to scan per query.
//! - Purges tombstones (deleted doc records) that would otherwise stay around.
//! - Improves cache locality for frequently-accessed data.
//!
//! ### Size-tiered merge policy
//!
//! Segments are grouped into "tiers" by size.  When a tier accumulates more
//! than `min_merge_count` segments, the smallest ones are merged.  The policy
//! favours merging small segments first — expensive I/O is amortised because
//! small segments have fewer bytes to rewrite.
//!
//! ### Rate limiting
//!
//! Background merges are rate-limited to avoid starving foreground indexing I/O.
//! The rate limiter tracks bytes written and sleeps the merge thread when the
//! instantaneous rate exceeds `io_rate_mb_per_sec`.  Setting the rate to `0`
//! disables limiting (useful in tests).
//!
//! ### Tombstone purge
//!
//! During merge, documents whose `doc_id` is flagged as deleted in the version
//! map are **omitted** from the output segment.  The tombstone sections of the
//! input segments are discarded.

use std::time::{Duration, Instant};

use crate::storage::segment::{SegmentId, SegmentMeta};

// ── MergePolicy trait ─────────────────────────────────────────────────────────

/// Decides which segments should be merged together.
pub trait MergePolicy: Send + Sync + 'static {
    /// Given the current set of segments, return the groups that should be
    /// merged.  Each inner `Vec` is one merge candidate set; the executor will
    /// merge them in the order returned.
    fn select_merges(&self, segments: &[SegmentMeta]) -> Vec<Vec<SegmentId>>;
}

// ── SizeTieredMergePolicy ─────────────────────────────────────────────────────

/// Merge segments within the same size tier when enough have accumulated.
///
/// Tiers are defined exponentially: tier 0 covers `[0, tier_size_mb)`, tier 1
/// covers `[tier_size_mb, tier_size_mb^2)`, etc.
#[derive(Debug, Clone)]
pub struct SizeTieredMergePolicy {
    /// Minimum number of segments in a tier before a merge is triggered.
    pub min_merge_count: usize,
    /// Maximum number of segments merged at once (to limit I/O spike).
    pub max_merge_count: usize,
    /// Tier boundary base in bytes (default: 5 MiB).
    pub tier_floor_bytes: u64,
    /// Maximum size a segment can reach before it is excluded from merges
    /// (already "large enough").
    pub max_merged_segment_bytes: u64,
    /// Upper bound on the SUM of input segment bytes in one merge batch.
    /// Issue #948: the merge executor materialises decoded + re-encoded
    /// copies of every input doc in memory (measured 5-9x the input bytes
    /// on mailbox-shaped docs), so an unbounded count-chunked batch of
    /// large segments is an unbounded heap spike.  A batch may exceed the
    /// cap only when even the tier's `min_merge_count` smallest segments
    /// already exceed it (otherwise no merge in that tier could ever run).
    /// 0 disables the bound (previous behaviour).
    pub max_batch_input_bytes: u64,
}

impl Default for SizeTieredMergePolicy {
    fn default() -> Self {
        Self {
            min_merge_count: 4,
            max_merge_count: 10,
            tier_floor_bytes: 5 * 1024 * 1024, // 5 MiB
            max_merged_segment_bytes: 5 * 1024 * 1024 * 1024, // 5 GiB
            max_batch_input_bytes: 512 * 1024 * 1024, // 512 MiB
        }
    }
}

impl SizeTieredMergePolicy {
    fn tier_for(&self, size_bytes: u64) -> u32 {
        if size_bytes == 0 {
            return 0;
        }
        let floor = self.tier_floor_bytes.max(1) as f64;
        let ratio = (size_bytes as f64 / floor).log2().max(0.0);
        ratio as u32
    }
}

impl MergePolicy for SizeTieredMergePolicy {
    fn select_merges(&self, segments: &[SegmentMeta]) -> Vec<Vec<SegmentId>> {
        // Group segments by tier
        let mut tiers: std::collections::BTreeMap<u32, Vec<&SegmentMeta>> =
            std::collections::BTreeMap::new();

        for seg in segments {
            // Skip segments that are already large
            if seg.size_bytes >= self.max_merged_segment_bytes {
                continue;
            }
            let tier = self.tier_for(seg.size_bytes);
            tiers.entry(tier).or_default().push(seg);
        }

        let mut merges = Vec::new();
        for (_tier, mut segs) in tiers {
            if segs.len() < self.min_merge_count {
                continue;
            }
            // Sort by size ascending — merge the smallest first.
            segs.sort_by_key(|s| s.size_bytes);

            // Emit multiple batches per tier so a single `select_merges`
            // call can schedule *all* the merges needed to collapse a
            // tier, instead of only the first `max_merge_count` segments.
            // Without this, a 700-segment tier-0 would need ~700 /
            // max_merge_count passes to converge.  The caller runs
            // batches sequentially and the spawn_blocking hand-off keeps
            // the runtime responsive, so there's no reason to
            // artificially hold batches back.
            //
            // #948 — batches are additionally cut on cumulative INPUT
            // bytes (`max_batch_input_bytes`): the executor holds decoded
            // + re-encoded copies of every input doc, so batch heap cost
            // scales with bytes, not segment count.  A batch only
            // overruns the cap when `min_merge_count` smallest segments
            // of the tier already exceed it by themselves.
            let id_sizes: Vec<(SegmentId, u64)> = segs
                .into_iter()
                .map(|s| (s.id.clone(), s.size_bytes))
                .collect();
            let mut start = 0usize;
            while start < id_sizes.len() {
                let mut batch: Vec<SegmentId> = Vec::new();
                let mut batch_bytes = 0u64;
                let mut i = start;
                while i < id_sizes.len() && batch.len() < self.max_merge_count {
                    let (id, size) = &id_sizes[i];
                    if self.max_batch_input_bytes > 0
                        && batch.len() >= self.min_merge_count
                        && batch_bytes + size > self.max_batch_input_bytes
                    {
                        break;
                    }
                    batch_bytes = batch_bytes.saturating_add(*size);
                    batch.push(id.clone());
                    i += 1;
                }
                if batch.len() >= self.min_merge_count {
                    merges.push(batch);
                }
                start = i;
            }
        }
        merges
    }
}

// ── RateLimiter ───────────────────────────────────────────────────────────────

/// Token-bucket rate limiter for merge I/O.
///
/// A merge is a background rewrite of live documents; without a budget it
/// competes with ingest for the same disk. `bytes_per_sec == 0` means unlimited.
pub struct RateLimiter {
    /// Bytes per second budget.  0 = unlimited.
    bytes_per_sec: u64,
    tokens: f64,
    last_refill: Instant,
}

impl RateLimiter {
    /// A limiter allowing `mb_per_sec` MiB/s (`0` = unlimited).
    #[must_use]
    pub fn new(mb_per_sec: u64) -> Self {
        Self {
            bytes_per_sec: mb_per_sec * 1024 * 1024,
            tokens: (mb_per_sec * 1024 * 1024) as f64,
            last_refill: Instant::now(),
        }
    }

    /// Consume `bytes` tokens; sleep if the bucket is exhausted.
    pub fn consume(&mut self, bytes: u64) {
        if self.bytes_per_sec == 0 {
            return; // unlimited
        }
        // Refill tokens proportional to elapsed time
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.tokens += elapsed * self.bytes_per_sec as f64;
        self.tokens = self.tokens.min(self.bytes_per_sec as f64); // cap at 1s of budget
        self.last_refill = now;

        self.tokens -= bytes as f64;
        if self.tokens < 0.0 {
            // Sleep until the bucket refills enough for the deficit
            let deficit = -self.tokens;
            let sleep_secs = deficit / self.bytes_per_sec as f64;
            std::thread::sleep(Duration::from_secs_f64(sleep_secs));
            self.tokens = 0.0;
            self.last_refill = Instant::now();
        }
    }
}

// ── MergeConfig ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct MergeConfig {
    /// Merge I/O rate limit in MiB/s.  0 = unlimited.
    pub io_rate_mb_per_sec: u64,
    /// How often the background merge thread checks for merge candidates.
    pub check_interval_ms: u64,
}

impl Default for MergeConfig {
    fn default() -> Self {
        Self {
            io_rate_mb_per_sec: 50,
            check_interval_ms: 5_000,
        }
    }
}
