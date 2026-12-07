//! Content-addressed snapshot storage and the per-turn capture runtime.
//!
//! The store only ever gains: every turn adds images and manifests, and a turn
//! that died between writing and renaming leaves its half-written files behind.
//! [`ReviewStore::sweep`] is what keeps that from accumulating - a mark and
//! sweep over the manifests that runs from the first turn of a process and then
//! at most once per [`SWEEP_INTERVAL`].

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use super::domain::{
    ChangeOperation, ChangeSet, ChangeSetStatus, Decision, MAX_BINARY_BYTES, MAX_TEXT_BYTES,
    ResourceFamily, ResourcePath, Review, ReviewSnapshot, SnapshotRef, SnapshotSource,
    SnapshotState, ToolRef, UnavailableReason, hex_lower, local_actor, new_id, now_ms, review_root,
};

/// How long one workspace waits between sweeps of its review store.
///
/// The sweep runs when a turn opens its runtime, and a turn is the only moment
/// that turns the store dirty. Walking every manifest on each of them would
/// cost a session its history length, so a workspace sweeps at most once per
/// interval - the first turn of a process always does, which is what clears
/// whatever the process before it left behind.
const SWEEP_INTERVAL: Duration = Duration::from_secs(300);

/// How long a captured object is left alone before it can be called an orphan.
///
/// A turn captures a file and writes the manifest that names it in two steps.
/// Another process sweeping in between would see an unreferenced blob that is
/// about to be referenced, so a young object is never deleted.
const ORPHAN_GRACE: Duration = Duration::from_secs(600);

/// A workspace-scoped review store.
#[derive(Debug, Clone)]
pub(crate) struct ReviewStore {
    root: PathBuf,
    workspace: PathBuf,
    /// How old an unreferenced object must be before a sweep removes it.
    grace: Duration,
}

/// What one [`ReviewStore::sweep`] removed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SweepReport {
    /// Interrupted writes: files a process died before renaming.
    pub(crate) temporaries: usize,
    /// Captured objects no manifest names.
    pub(crate) orphans: usize,
    /// The bytes those objects held.
    pub(crate) bytes: u64,
}

impl SweepReport {
    /// Whether the store was already clean.
    pub(crate) fn is_empty(&self) -> bool {
        self.temporaries == 0 && self.orphans == 0
    }
}

impl std::fmt::Display for SweepReport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} temporaries, {} objects ({} bytes)",
            self.temporaries, self.orphans, self.bytes
        )
    }
}

impl ReviewStore {
    /// Open the store for a workspace. No I/O happens until a write or read.
    pub(crate) fn open(workspace: &Path) -> Self {
        let workspace = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.to_path_buf());
        Self {
            root: review_root(&workspace),
            workspace,
            grace: ORPHAN_GRACE,
        }
    }

    /// The same store, judging orphans by another grace. Tests only: the
    /// default grace keeps a blob a turn has not yet written a manifest for.
    #[cfg(test)]
    fn with_grace(self, grace: Duration) -> Self {
        Self { grace, ..self }
    }

    /// Create the directory skeleton.
    ///
    /// The review root is bsh's own state, like `.bsh-run` and `.bsh-spill`, so
    /// it carries the ignore rule those folders carry: a workspace whose `.bsh`
    /// predates bsh writing one - or whose repository ignores only its own top
    /// level - would otherwise see the store in `git status` as soon as a turn
    /// captured a file.
    pub(crate) fn ensure(&self) -> io::Result<()> {
        fs::create_dir_all(self.root.join("objects"))?;
        fs::create_dir_all(self.root.join("changesets"))?;
        fs::create_dir_all(self.root.join("reviews"))?;
        if let Err(error) = crate::untracked::keep_untracked(&self.root) {
            log::debug!("the review root could not be kept out of git: {error}");
        }
        Ok(())
    }

    /// Remove what interrupted writes and superseded captures left behind.
    ///
    /// Two kinds of file live in the review root without serving anyone. A
    /// *temporary* is what [`write_atomic`] and [`Self::put_blob`] create before
    /// renaming it into place: a process that dies in between leaves it there
    /// forever. An *orphan* is a captured object no manifest names - a `before`
    /// image whose tool wrote the same bytes back, or a revision an open
    /// changeset replaced. Both accumulate one turn at a time and are never read
    /// again, so a store nothing sweeps grows without bound.
    ///
    /// Pruning is a mark and sweep over the manifests: every hash a changeset
    /// names is live, every other object goes once it is older than the store's
    /// grace. A manifest that cannot be read stops pruning entirely - this
    /// process cannot know what it references, and deleting a live image would
    /// corrupt a review - so only the temporaries are removed then.
    pub(crate) fn sweep(&self) -> io::Result<SweepReport> {
        let temporaries = self.remove_temporaries();
        let Some(live) = self.live_hashes() else {
            return Ok(SweepReport {
                temporaries,
                ..SweepReport::default()
            });
        };
        let mut report = SweepReport {
            temporaries,
            ..SweepReport::default()
        };
        let Ok(shards) = fs::read_dir(self.root.join("objects")) else {
            return Ok(report);
        };
        for shard in shards.flatten() {
            let dir = shard.path();
            let Some(shard_name) = dir.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Ok(files) = fs::read_dir(&dir) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if is_temporary(name) || live.contains(&format!("{shard_name}{name}")) {
                    continue;
                }
                let size = file.metadata().map(|meta| meta.len()).unwrap_or(0);
                if !self.past_grace(&path) || fs::remove_file(&path).is_err() {
                    continue;
                }
                report.orphans += 1;
                report.bytes += size;
            }
            // An emptied shard would otherwise stay behind as the one thing in
            // the store that names no object at all.
            let _ = fs::remove_dir(&dir);
        }
        Ok(report)
    }

    /// Delete the temporaries every directory under the root holds, and answer
    /// how many went.
    fn remove_temporaries(&self) -> usize {
        let mut removed = 0;
        for dir in [self.root.join("changesets"), self.root.join("reviews")] {
            removed += remove_temporaries_in(&dir);
        }
        if let Ok(shards) = fs::read_dir(self.root.join("objects")) {
            removed += remove_temporaries_in(&self.root.join("objects"));
            for shard in shards.flatten() {
                removed += remove_temporaries_in(&shard.path());
            }
        }
        removed
    }

    /// Every object hash the store's manifests name, or `None` when one of them
    /// cannot be read or read as a manifest.
    ///
    /// Reads the manifests as JSON rather than through the typed records: what
    /// matters here is the complete set of object references, and a schema the
    /// process does not know yet must not be read as "references nothing".
    fn live_hashes(&self) -> Option<HashSet<String>> {
        let mut live = HashSet::new();
        for dir in [self.root.join("changesets"), self.root.join("reviews")] {
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return None,
            };
            for entry in entries {
                let path = entry.ok()?.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                    continue;
                }
                let bytes = fs::read(&path).ok()?;
                let manifest: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
                collect_hashes(&manifest, &mut live);
            }
        }
        Some(live)
    }

    /// Whether `path` is old enough that no turn can still be about to name it.
    fn past_grace(&self, path: &Path) -> bool {
        if self.grace.is_zero() {
            return true;
        }
        let Ok(modified) = fs::metadata(path).and_then(|meta| meta.modified()) else {
            return false;
        };
        modified
            .elapsed()
            .map(|age| age >= self.grace)
            .unwrap_or(false)
    }

    /// Read one file as a snapshot image.
    pub(crate) fn capture(&self, path: &Path, source: SnapshotSource) -> SnapshotState {
        let path = &canonical_target(path);
        if path.strip_prefix(&self.workspace).is_err() {
            return SnapshotState::Unavailable(UnavailableReason::OutsideWorkspace);
        }
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return SnapshotState::Absent;
            }
            Err(error) => {
                return SnapshotState::Unavailable(UnavailableReason::ReadFailed(
                    error.to_string(),
                ));
            }
        };
        if !metadata.is_file() {
            return SnapshotState::Unavailable(UnavailableReason::ReadFailed(
                "not a regular file".to_string(),
            ));
        }
        let family = family_for(path, &[]);
        let limit = if family.is_text() {
            MAX_TEXT_BYTES
        } else {
            MAX_BINARY_BYTES
        };
        if metadata.len() > limit {
            return SnapshotState::Unavailable(UnavailableReason::TooLarge {
                bytes: metadata.len(),
                limit,
            });
        }
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) => {
                return SnapshotState::Unavailable(UnavailableReason::ReadFailed(
                    error.to_string(),
                ));
            }
        };
        let family = family_for(path, &bytes);
        let limit = if family.is_text() {
            MAX_TEXT_BYTES
        } else {
            MAX_BINARY_BYTES
        };
        if bytes.len() as u64 > limit {
            return SnapshotState::Unavailable(UnavailableReason::TooLarge {
                bytes: bytes.len() as u64,
                limit,
            });
        }
        let mode = mode_of(&metadata);
        match self.put_blob(&bytes, family, mode, source) {
            Ok(snapshot) => SnapshotState::Present(snapshot),
            Err(error) => {
                SnapshotState::Unavailable(UnavailableReason::ReadFailed(error.to_string()))
            }
        }
    }

    /// Store one content-addressed image.
    pub(crate) fn put_blob(
        &self,
        bytes: &[u8],
        family: ResourceFamily,
        mode: u32,
        source: SnapshotSource,
    ) -> io::Result<SnapshotRef> {
        self.ensure()?;
        let hash = hash_bytes(bytes);
        let hex = hash.strip_prefix("sha256:").unwrap_or(&hash);
        let dir = self.root.join("objects").join(&hex[..2]);
        fs::create_dir_all(&dir)?;
        let target = dir.join(&hex[2..]);
        if !target.exists() {
            let temporary = dir.join(format!(".tmp-{}", new_id()));
            fs::write(&temporary, bytes)?;
            match fs::rename(&temporary, &target) {
                Ok(()) => {}
                Err(error) if target.exists() => {
                    let _ = fs::remove_file(&temporary);
                    let _ = error;
                }
                Err(error) => {
                    let _ = fs::remove_file(&temporary);
                    return Err(error);
                }
            }
        }
        Ok(SnapshotRef {
            hash,
            bytes: bytes.len() as u64,
            media_type: media_type(family).to_string(),
            family,
            mode,
            source,
        })
    }

    /// Read a blob and verify its hash.
    pub(crate) fn read_blob(&self, hash: &str) -> io::Result<Vec<u8>> {
        let hex = hash.strip_prefix("sha256:").unwrap_or(hash);
        if hex.len() < 3 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad hash"));
        }
        let path = self.root.join("objects").join(&hex[..2]).join(&hex[2..]);
        let bytes = fs::read(&path)?;
        if hash_bytes(&bytes) != hash {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot hash mismatch",
            ));
        }
        Ok(bytes)
    }

    /// Persist one changeset manifest.
    pub(crate) fn save_changeset(&self, set: &ChangeSet) -> io::Result<()> {
        self.ensure()?;
        let path = self
            .root
            .join("changesets")
            .join(format!("{}.json", set.id));
        write_atomic(&path, &serde_json::to_vec_pretty(set)?)
    }

    /// Load every changeset for one session, oldest first.
    pub(crate) fn load_changesets(&self, session: &str) -> Vec<ChangeSet> {
        self.load_changesets_result(session).unwrap_or_default()
    }

    /// Load every changeset for one session, failing when a record is unreadable.
    ///
    /// The lenient [`Self::load_changesets`] answers a review tab, which keeps
    /// drawing the records it could read. A client that must tell "this session
    /// changed nothing" from "this store cannot be read" asks here instead, so a
    /// corrupt manifest is reported rather than silently dropped.
    pub(crate) fn load_changesets_result(&self, session: &str) -> io::Result<Vec<ChangeSet>> {
        let dir = self.root.join("changesets");
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut sets: Vec<ChangeSet> = Vec::new();
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let bytes = fs::read(&path)?;
            let set: ChangeSet = serde_json::from_slice(&bytes).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: {error}", path.display()),
                )
            })?;
            if set.session == session {
                sets.push(set);
            }
        }
        sets.sort_by_key(|set| set.created_at_ms);
        Ok(sets)
    }

    /// Load the newest changeset for one session.
    pub(crate) fn load_latest(&self, session: &str) -> Option<ChangeSet> {
        self.load_changesets(session).into_iter().last()
    }

    /// Load one changeset by id.
    pub(crate) fn load_changeset(&self, id: &str) -> Option<ChangeSet> {
        let path = self.root.join("changesets").join(format!("{id}.json"));
        let bytes = fs::read(path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Persist one review.
    pub(crate) fn save_review(&self, review: &Review) -> io::Result<()> {
        self.ensure()?;
        let path = self
            .root
            .join("reviews")
            .join(format!("{}.json", review.change_set_id));
        write_atomic(&path, &serde_json::to_vec_pretty(review)?)
    }

    /// Load the review for a changeset.
    pub(crate) fn load_review(&self, change_set_id: &str) -> Option<Review> {
        let path = self
            .root
            .join("reviews")
            .join(format!("{change_set_id}.json"));
        let bytes = fs::read(path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Load or create the review for a sealed changeset.
    pub(crate) fn review_for(&self, set: &ChangeSet) -> io::Result<Review> {
        if let Some(mut review) = self.load_review(&set.id) {
            if let Some(digest) = &set.digest {
                review.refresh(digest);
            }
            return Ok(review);
        }
        let review = Review::open(set);
        self.save_review(&review)?;
        Ok(review)
    }

    /// Load the newest snapshot for a session.
    pub(crate) fn load_snapshot(&self, session: &str) -> Option<ReviewSnapshot> {
        let changeset = self.load_latest(session)?;
        if matches!(changeset.status, ChangeSetStatus::Open) {
            return None;
        }
        let review = self.review_for(&changeset).ok()?;
        let mut review = review;
        if let Some(digest) = &changeset.digest {
            review.refresh(digest);
        }
        Some(ReviewSnapshot { changeset, review })
    }

    /// Attach a task id and attempt id to a sealed changeset.
    pub(crate) fn link_task(
        &self,
        change_set_id: &str,
        task: &str,
        attempt: &str,
    ) -> io::Result<()> {
        let Some(mut set) = self.load_changeset(change_set_id) else {
            return Ok(());
        };
        set.task = Some(task.to_string());
        set.attempt = Some(attempt.to_string());
        self.save_changeset(&set)
    }

    /// Load the snapshot for one changeset id.
    pub(crate) fn load_snapshot_for(&self, change_set_id: &str) -> Option<ReviewSnapshot> {
        let changeset = self.load_changeset(change_set_id)?;
        if matches!(changeset.status, ChangeSetStatus::Open) {
            return None;
        }
        let mut review = self.review_for(&changeset).ok()?;
        if let Some(digest) = &changeset.digest {
            review.refresh(digest);
        }
        Some(ReviewSnapshot { changeset, review })
    }

    /// Record a decision and append an audit event.
    pub(crate) fn decide(
        &self,
        change_set_id: &str,
        decision: Decision,
        rationale: String,
    ) -> Result<Review, String> {
        let set = self
            .load_changeset(change_set_id)
            .ok_or_else(|| "the change set no longer exists".to_string())?;
        let mut review = self
            .load_review(change_set_id)
            .ok_or_else(|| "the review no longer exists".to_string())?;
        let digest = set.digest.clone().unwrap_or_default();
        review.decide(decision, local_actor(), rationale.clone(), &digest)?;
        self.save_review(&review)
            .map_err(|error| error.to_string())?;
        let decision = match decision {
            Decision::Approve => "approve",
            Decision::Reject => "reject",
            Decision::RequestChanges => "request_changes",
        };
        let event = serde_json::json!({
            "at_ms": now_ms(),
            "session": set.session,
            "change_set": change_set_id,
            "review": review.id,
            "decision": decision,
            "actor": local_actor(),
            "digest": digest,
            "rationale": rationale,
        });
        let _ = self.append_audit(&event);
        Ok(review)
    }

    fn append_audit(&self, event: &serde_json::Value) -> io::Result<()> {
        use std::io::Write as _;
        self.ensure()?;
        let path = self.root.join("audit.jsonl");
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        writeln!(file, "{event}")?;
        Ok(())
    }
}

/// The per-turn capture runtime shared by the file tools.
#[derive(Debug)]
pub(crate) struct ReviewRuntime {
    store: ReviewStore,
    workspace: PathBuf,
    inner: Mutex<RuntimeInner>,
}

#[derive(Debug)]
struct RuntimeInner {
    set: ChangeSet,
    sealed: bool,
}

impl ReviewRuntime {
    /// Open a runtime for one turn.
    ///
    /// A turn is where the store gains objects and manifest temporaries, so it
    /// is also where the store is swept when [`sweep_workspace`] is due. The
    /// sweep is housekeeping - a store it cannot tidy is logged and the turn
    /// runs anyway.
    pub(crate) fn new(workspace: &Path, session: &str) -> io::Result<Arc<Self>> {
        let store = ReviewStore::open(workspace);
        store.ensure()?;
        sweep_workspace(workspace);
        let workspace = store.workspace.clone();
        Ok(Arc::new(Self {
            store,
            workspace,
            inner: Mutex::new(RuntimeInner {
                set: ChangeSet::new(session, None),
                sealed: false,
            }),
        }))
    }

    /// The changeset id, for task and audit links.
    pub(crate) fn change_set_id(&self) -> String {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set
            .id
            .clone()
    }

    /// Capture before a mutation.
    pub(crate) fn before(&self, path: &Path) -> SnapshotState {
        self.store.capture(path, SnapshotSource::ToolBefore)
    }

    /// Capture after a mutation and append the revision.
    pub(crate) fn record(
        &self,
        path: &Path,
        operation: ChangeOperation,
        before: SnapshotState,
        tool: &str,
    ) {
        let path = canonical_target(path);
        let path = path.as_path();
        let after = self.store.capture(path, SnapshotSource::ToolAfter);
        if SnapshotState::same_content(&before, &after) {
            return;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.sealed {
            return;
        }
        let relative = ResourcePath::new(&self.workspace, path);
        if inner.set.add_revision(
            relative,
            operation,
            before,
            after,
            Some(ToolRef::named(tool)),
        ) && let Err(error) = self.store.save_changeset(&inner.set)
        {
            log::warn!("review manifest could not be saved: {error}");
        }
    }

    /// Whether this turn wrote anything.
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set
            .changes
            .is_empty()
    }

    /// Seal the changeset and create its review.
    pub(crate) fn seal(&self) -> Option<ReviewSnapshot> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.sealed {
            return None;
        }
        inner.sealed = true;
        if inner.set.changes.is_empty() {
            inner.set.status = ChangeSetStatus::Sealed;
            inner.set.sealed_at_ms = Some(now_ms());
            return None;
        }
        let _ = inner.set.seal();
        if let Err(error) = self.store.save_changeset(&inner.set) {
            log::warn!("review manifest could not be sealed: {error}");
            return None;
        }
        match self.store.review_for(&inner.set) {
            Ok(review) => Some(ReviewSnapshot {
                changeset: inner.set.clone(),
                review,
            }),
            Err(error) => {
                log::warn!("review could not be created: {error}");
                None
            }
        }
    }
}

/// Read a snapshot image as text, when it is text.
pub(crate) fn snapshot_text(store: &ReviewStore, state: &SnapshotState) -> Option<String> {
    let SnapshotState::Present(snapshot) = state else {
        return None;
    };
    if !snapshot.family.is_text() {
        return None;
    }
    let bytes = store.read_blob(&snapshot.hash).ok()?;
    String::from_utf8(bytes).ok()
}

/// Whether a file name is an interrupted write rather than a record.
///
/// [`write_atomic`] names its temporary by replacing the real extension with
/// `tmp-<id>`, so the marker sits in the middle of the name; the object store
/// writes `.tmp-<id>` as the whole name. Both carry it.
fn is_temporary(name: &str) -> bool {
    name.contains(".tmp-")
}

/// Remove the temporaries in one directory and answer how many went.
fn remove_temporaries_in(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let temporary = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_temporary);
        if temporary && path.is_file() && fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Add every `hash` string a manifest names to `live`.
///
/// Walks the document rather than the typed records so a field this build does
/// not know yet still counts as a reference: a hash that names nothing costs
/// one skipped file, a missing one would delete a live image.
fn collect_hashes(value: &serde_json::Value, live: &mut HashSet<String>) {
    match value {
        serde_json::Value::Object(fields) => {
            for (key, value) in fields {
                if key == "hash"
                    && let Some(hash) = value.as_str()
                {
                    live.insert(hash.strip_prefix("sha256:").unwrap_or(hash).to_string());
                }
                collect_hashes(value, live);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_hashes(item, live);
            }
        }
        _ => {}
    }
}

/// Sweep `workspace`'s review store when it is due, and answer what went.
///
/// The gate every caller shares: a turn ([`ReviewRuntime::new`]) and the Host's
/// timer ([`maintain`]) both ask this, so whichever comes first clears what a
/// dead process left and neither walks the store again inside
/// [`SWEEP_INTERVAL`]. A workspace with no `.bsh/review` has nothing to tidy -
/// neither a start nor a turn is a reason to make one.
pub(crate) fn sweep_workspace(workspace: &Path) -> Option<SweepReport> {
    let root = review_root(workspace);
    if !root.is_dir() || !sweep_due(&root) {
        return None;
    }
    sweep_now(workspace)
}

/// Keep `workspace`'s review store swept for as long as the process serves it.
///
/// The Host starts this when it opens: [`SWEEP_INTERVAL`] is the cadence, and
/// the first sweep happens before the first wait, so a store a dead process left
/// dirty is collected by the start itself.
pub(crate) fn maintain(workspace: &Path, stop: &AtomicBool) {
    maintain_every(workspace, stop, SWEEP_INTERVAL);
}

/// Sweep now, then keep sweeping every `interval` until `stop` is set.
///
/// This is the timer a start installs: the Host runs it on a thread of its own
/// for as long as it serves the folder, so a session that never ends cannot grow
/// a store for the whole of it - and the sweep it does before its first wait is
/// what collects a store a dead process left dirty. `stop` belongs to the Host
/// and ends the loop when the Host drains.
pub(crate) fn maintain_every(workspace: &Path, stop: &AtomicBool, interval: Duration) {
    sweep_workspace(workspace);
    while !wait_or_stop(stop, interval) {
        sweep_now(workspace);
    }
}

/// Sweep `workspace`'s store now, whatever the gate says, and answer what went.
///
/// Never creates the store: a workspace whose review root is gone has nothing to
/// tidy, and neither a start nor a timer is a reason to make one.
fn sweep_now(workspace: &Path) -> Option<SweepReport> {
    let store = ReviewStore::open(workspace);
    if !store.root.is_dir() {
        return None;
    }
    note_swept(&store.root);
    match store.sweep() {
        Ok(report) if report.is_empty() => None,
        Ok(report) => {
            log::info!("review store swept in {}: {report}", store.root.display());
            Some(report)
        }
        Err(error) => {
            log::warn!(
                "review store {} could not be swept: {error}",
                store.root.display()
            );
            None
        }
    }
}

/// Sleep one interval in short steps, answering whether `stop` was raised.
///
/// A timer that slept the whole interval in one call would keep a drained Host's
/// thread alive for that long; a quarter second is close enough to notice.
fn wait_or_stop(stop: &AtomicBool, interval: Duration) -> bool {
    let end = Instant::now() + interval;
    loop {
        if stop.load(Ordering::Relaxed) {
            return true;
        }
        let now = Instant::now();
        if now >= end {
            return stop.load(Ordering::Relaxed);
        }
        std::thread::sleep((end - now).min(Duration::from_millis(250)));
    }
}

/// When each workspace's store was last swept by this process.
fn sweep_times() -> &'static Mutex<HashMap<PathBuf, Instant>> {
    static LAST: std::sync::OnceLock<Mutex<HashMap<PathBuf, Instant>>> = std::sync::OnceLock::new();
    LAST.get_or_init(Default::default)
}

/// Whether `root` is due a sweep, remembering this one when it is.
///
/// The first call for a workspace in a process always answers `true` - that is
/// the sweep clearing what a crashed process left - and later calls answer
/// `true` once [`SWEEP_INTERVAL`] has passed, so a long session still collects
/// its own orphans without walking every manifest on every turn.
fn sweep_due(root: &Path) -> bool {
    let mut last = sweep_times()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = Instant::now();
    match last.get(root) {
        Some(swept) if now.duration_since(*swept) < SWEEP_INTERVAL => false,
        _ => {
            last.insert(root.to_path_buf(), now);
            true
        }
    }
}

/// Record that `root` was just swept, so a turn does not sweep it again.
fn note_swept(root: &Path) {
    sweep_times()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(root.to_path_buf(), Instant::now());
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension(format!("tmp-{}", new_id()));
    fs::write(&temporary, bytes)?;
    if path.exists() {
        fs::remove_file(path)?;
    }
    match fs::rename(&temporary, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            Err(error)
        }
    }
}

fn canonical_target(path: &Path) -> PathBuf {
    let mut tail = Vec::new();
    let mut cursor = path.to_path_buf();
    loop {
        if let Ok(real) = cursor.canonicalize() {
            let mut out = real;
            for part in tail.iter().rev() {
                out.push(part);
            }
            return out;
        }
        let Some(name) = cursor.file_name().map(|name| name.to_os_string()) else {
            return path.to_path_buf();
        };
        tail.push(name);
        let Some(parent) = cursor.parent() else {
            return path.to_path_buf();
        };
        cursor = parent.to_path_buf();
    }
}

fn hash_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("sha256:{}", hex_lower(hasher.finalize().as_slice()))
}

fn mode_of(metadata: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode()
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        0o644
    }
}

fn family_for(path: &Path, bytes: &[u8]) -> ResourceFamily {
    let ext = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(
        ext.as_str(),
        "rs" | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "py"
            | "go"
            | "c"
            | "h"
            | "cc"
            | "cpp"
            | "hpp"
            | "java"
            | "kt"
            | "swift"
            | "rb"
            | "php"
            | "cs"
            | "sh"
            | "bash"
            | "zsh"
            | "html"
            | "css"
            | "scss"
            | "sql"
            | "lua"
            | "zig"
    ) {
        return ResourceFamily::Code;
    }
    if matches!(
        ext.as_str(),
        "toml" | "yaml" | "yml" | "json" | "ini" | "conf" | "env"
    ) {
        return ResourceFamily::Config;
    }
    if matches!(ext.as_str(), "md" | "markdown" | "mdx") {
        return ResourceFamily::Markdown;
    }
    if matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "tif" | "tiff"
    ) {
        return ResourceFamily::Image;
    }
    if ext == "pdf" {
        return ResourceFamily::Pdf;
    }
    if matches!(ext.as_str(), "doc" | "docx" | "rtf" | "odt") {
        return ResourceFamily::Document;
    }
    if matches!(ext.as_str(), "xls" | "xlsx" | "ods" | "csv") {
        return ResourceFamily::Spreadsheet;
    }
    if matches!(
        ext.as_str(),
        "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "rar"
    ) {
        return ResourceFamily::Archive;
    }
    if bytes.is_empty() || std::str::from_utf8(bytes).is_ok() {
        return ResourceFamily::Text;
    }
    ResourceFamily::Binary
}

fn media_type(family: ResourceFamily) -> &'static str {
    match family {
        ResourceFamily::Text => "text/plain",
        ResourceFamily::Code => "text/plain",
        ResourceFamily::Config => "application/json",
        ResourceFamily::Markdown => "text/markdown",
        ResourceFamily::Image => "image/*",
        ResourceFamily::Pdf => "application/pdf",
        ResourceFamily::Document => "application/octet-stream",
        ResourceFamily::Spreadsheet => {
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
        }
        ResourceFamily::Archive => "application/zip",
        ResourceFamily::Binary => "application/octet-stream",
        ResourceFamily::Unknown => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::domain::CaptureMode;

    fn scratch(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("bsh-review-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn exact_capture_records_before_and_after() {
        let root = scratch("exact");
        let path = root.join("src").join("lib.rs");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "fn old() {}\n").unwrap();
        let runtime = ReviewRuntime::new(&root, "session").unwrap();
        let before = runtime.before(&path);
        fs::write(&path, "fn new() {}\n").unwrap();
        runtime.record(&path, ChangeOperation::Write, before, "write_file");
        let snapshot = runtime.seal().expect("a sealed changeset");
        assert_eq!(snapshot.changeset.changes.len(), 1);
        assert_eq!(snapshot.changeset.capture, CaptureMode::Exact);
        assert!(snapshot.changeset.digest.is_some());
        assert_eq!(snapshot.review.change_set_id, snapshot.changeset.id);
        assert!(!snapshot.review.findings.is_empty());
    }

    #[test]
    fn unchanged_write_is_not_a_change() {
        let root = scratch("unchanged");
        let path = root.join("a.txt");
        fs::write(&path, "same").unwrap();
        let runtime = ReviewRuntime::new(&root, "session").unwrap();
        let before = runtime.before(&path);
        runtime.record(&path, ChangeOperation::Write, before, "write_file");
        assert!(runtime.is_empty());
    }

    #[test]
    fn blob_corruption_is_detected() {
        let root = scratch("corrupt");
        let store = ReviewStore::open(&root);
        let snapshot = store
            .put_blob(
                b"hello",
                ResourceFamily::Text,
                0o644,
                SnapshotSource::ToolBefore,
            )
            .unwrap();
        let hex = snapshot.hash.strip_prefix("sha256:").unwrap();
        let path = store.root.join("objects").join(&hex[..2]).join(&hex[2..]);
        fs::write(path, b"tampered").unwrap();
        assert!(store.read_blob(&snapshot.hash).is_err());
    }

    #[test]
    fn a_moved_digest_refuses_the_old_decision() {
        let root = scratch("stale");
        let path = root.join("a.txt");
        fs::write(&path, "one").unwrap();
        let runtime = ReviewRuntime::new(&root, "session").unwrap();
        let before = runtime.before(&path);
        fs::write(&path, "two").unwrap();
        runtime.record(&path, ChangeOperation::Write, before, "write_file");
        let snapshot = runtime.seal().expect("sealed");
        let store = ReviewStore::open(&root);
        let mut set = store
            .load_changeset(&snapshot.changeset.id)
            .expect("the manifest");
        set.digest = Some("sha256:moved".to_string());
        store.save_changeset(&set).expect("the moved manifest");
        let refused = store.decide(
            &snapshot.changeset.id,
            Decision::Approve,
            "stale approval".into(),
        );
        assert!(refused.is_err(), "a decision cannot outlive its digest");
    }

    #[test]
    fn a_sweep_removes_an_interrupted_write() {
        let root = scratch("sweep-temporary");
        let store = ReviewStore::open(&root).with_grace(Duration::ZERO);
        store.ensure().unwrap();
        let temporary = store
            .root
            .join("changesets")
            .join("abc.tmp-0190-not-renamed");
        fs::write(&temporary, "half a manifest").unwrap();
        let object_temporary = store.root.join("objects").join(".tmp-0190-partial");
        fs::write(&object_temporary, "half an object").unwrap();
        let report = store.sweep().unwrap();
        assert_eq!(report.temporaries, 2);
        assert!(!temporary.exists());
        assert!(!object_temporary.exists());
        // The skeleton a turn writes into is not what a sweep collects.
        assert!(store.root.join("changesets").is_dir());
        assert!(store.root.join("reviews").is_dir());
    }

    #[test]
    fn a_sweep_removes_an_object_no_manifest_names() {
        let root = scratch("sweep-orphan");
        let path = root.join("a.txt");
        fs::write(&path, "one").unwrap();
        let runtime = ReviewRuntime::new(&root, "session").unwrap();
        let before = runtime.before(&path);
        fs::write(&path, "two").unwrap();
        runtime.record(&path, ChangeOperation::Write, before, "write_file");
        let snapshot = runtime.seal().expect("sealed");
        let store = ReviewStore::open(&root).with_grace(Duration::ZERO);
        // Nobody names this: what a capture whose tool wrote the same bytes
        // back leaves in the object store.
        let orphan = store
            .put_blob(
                b"superseded",
                ResourceFamily::Text,
                0o644,
                SnapshotSource::ToolBefore,
            )
            .unwrap();
        let orphan_hex = orphan.hash.strip_prefix("sha256:").unwrap();
        let orphan_path = store
            .root
            .join("objects")
            .join(&orphan_hex[..2])
            .join(&orphan_hex[2..]);
        assert!(orphan_path.is_file());
        let report = store.sweep().unwrap();
        assert_eq!(report.orphans, 1);
        assert_eq!(report.bytes, b"superseded".len() as u64);
        assert!(!orphan_path.exists(), "the unreferenced object is gone");
        // Every image the sealed review names is still there and still reads.
        for change in &snapshot.changeset.changes {
            for revision in &change.revisions {
                for state in [&revision.before, &revision.after] {
                    let SnapshotState::Present(image) = state else {
                        continue;
                    };
                    assert_eq!(
                        store.read_blob(&image.hash).expect("a live image"),
                        if image.source == SnapshotSource::ToolBefore {
                            b"one".to_vec()
                        } else {
                            b"two".to_vec()
                        }
                    );
                }
            }
        }
        // A second sweep finds the store clean.
        assert!(store.sweep().unwrap().is_empty());
    }

    #[test]
    fn a_fresh_object_is_left_for_the_turn_that_captured_it() {
        let root = scratch("sweep-grace");
        let store = ReviewStore::open(&root);
        store.ensure().unwrap();
        let fresh = store
            .put_blob(
                b"about to be named",
                ResourceFamily::Text,
                0o644,
                SnapshotSource::ToolBefore,
            )
            .unwrap();
        let report = store.sweep().unwrap();
        assert_eq!(report.orphans, 0, "a young object is not an orphan yet");
        assert!(store.read_blob(&fresh.hash).is_ok());
    }

    #[test]
    fn a_startup_sweep_tidies_a_store_and_makes_none_where_there_is_none() {
        let root = scratch("sweep-startup");
        // A workspace that never reviewed anything has nothing to tidy, and a
        // start is not a reason to create a store in it.
        assert_eq!(sweep_workspace(&root), None);
        assert!(!root.join(".bsh").exists(), "no store was created");
        let store = ReviewStore::open(&root);
        store.ensure().unwrap();
        let stale = store
            .root
            .join("changesets")
            .join("0190-interrupted.tmp-0190-not-renamed");
        fs::write(&stale, "half a manifest").unwrap();
        let report = sweep_workspace(&root).expect("the first start sweeps");
        assert_eq!(report.temporaries, 1);
        assert!(!stale.exists(), "the interrupted write is gone");
        // One sweep per process and workspace: the first turn after the start
        // does not walk the whole store again.
        assert_eq!(sweep_workspace(&root), None);
        // The store itself is what a turn writes into, so it stays.
        assert!(store.root.join("changesets").is_dir());
    }

    #[test]
    fn the_timer_keeps_collecting_until_it_is_stopped() {
        let root = scratch("maintain");
        let store = ReviewStore::open(&root);
        store.ensure().unwrap();
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| maintain_every(&root, &stop, Duration::from_millis(25)));
            // Two rounds: the first one a turn may leave behind after the start
            // sweep, the second is what only a timer still running collects.
            for round in ["first", "second"] {
                std::thread::sleep(Duration::from_millis(100));
                let late = store
                    .root
                    .join("changesets")
                    .join(format!("{round}.tmp-0190-unrenamed"));
                fs::write(&late, "half a manifest").unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while late.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(!late.exists(), "the timer collects the {round} one");
            }
            stop.store(true, Ordering::Relaxed);
        });
    }

    #[test]
    fn an_unreadable_manifest_stops_orphan_pruning() {
        let root = scratch("sweep-unreadable");
        let store = ReviewStore::open(&root).with_grace(Duration::ZERO);
        store.ensure().unwrap();
        let manifest = store.root.join("changesets").join("broken.json");
        fs::write(&manifest, "{ not a manifest").unwrap();
        let orphan = store
            .put_blob(
                b"maybe live",
                ResourceFamily::Text,
                0o644,
                SnapshotSource::ToolBefore,
            )
            .unwrap();
        let report = store.sweep().unwrap();
        assert_eq!(
            report.orphans, 0,
            "nothing goes while a reference is unknown"
        );
        assert!(store.read_blob(&orphan.hash).is_ok());
        assert!(manifest.exists(), "the manifest is the reader's to repair");
    }

    #[test]
    fn a_session_sweeps_once_per_interval() {
        let root = scratch("sweep-due");
        assert!(sweep_due(&root), "a process sweeps on its first turn");
        assert!(!sweep_due(&root), "and not again within the interval");
    }

    #[test]
    fn the_store_keeps_itself_out_of_git() {
        let root = scratch("ignored");
        let store = ReviewStore::open(&root);
        store.ensure().unwrap();
        assert_eq!(
            fs::read_to_string(store.root.join(crate::untracked::GITIGNORE)).expect("the rule"),
            crate::untracked::IGNORE_EVERYTHING
        );
    }

    #[test]
    fn decision_is_bound_to_the_digest() {
        let root = scratch("decision");
        let path = root.join("a.txt");
        fs::write(&path, "one").unwrap();
        let runtime = ReviewRuntime::new(&root, "session").unwrap();
        let before = runtime.before(&path);
        fs::write(&path, "two").unwrap();
        runtime.record(&path, ChangeOperation::Write, before, "write_file");
        let snapshot = runtime.seal().expect("sealed");
        let decided = ReviewStore::open(&root)
            .decide(
                &snapshot.changeset.id,
                Decision::Approve,
                "looks right".into(),
            )
            .expect("decided");
        assert_eq!(
            decided.status,
            crate::review::domain::ReviewStatus::Approved
        );
        assert_eq!(decided.decisions.len(), 1);
    }
}
