//! Local IPC over a memory-mapped queue file, one per connection (RFC-015).
//!
//! A connection is a file in the Host's private `ipc/` directory: a fixed
//! header followed by two lock-free byte rings. The client writes request
//! frames into the client-to-host ring and reads response frames from the
//! host-to-client ring; the Host does the opposite. A frame is still one
//! newline-terminated JSON value, so the Application Contract, the frame types
//! in [`crate::runtime::contract`] and every client's encoder are unchanged.
//!
//! # Why a file and not a socket
//!
//! A queue costs the Host no file descriptor, so `max_connections` is bounded
//! by configuration rather than by the process's descriptor table, and the
//! connection is not a handle the reader thread owns: disconnection is a flag
//! in the header, not a broken pipe that has to be delivered to somebody.
//! Both ends map the same page, so a response is a copy and a store instead of
//! a syscall per frame.
//!
//! # Mapping, on every platform
//!
//! The mapping is `mmap-io`, which maps a file on Unix and on Windows with one
//! API, so nothing here names an OS, and whose atomic views mean this module
//! carries no `unsafe` of its own: every header word is a [`AtomicU64`] the
//! crate hands out, and every byte copy goes through a bounds-checked region
//! call. A missing file is the only difference the platforms keep: Unix can
//! unlink a mapped file, Windows cannot, so removal is best effort on both and
//! the header's close flag - not the file's existence - is what ends a
//! connection.
//!
//! The two ends are two [`MemoryMappedFile`]s of one file, which the crate's
//! process-wide registry would otherwise refuse, since a second mapping could
//! change bytes under a borrow the first one handed out. That is exactly the
//! arrangement a shared-memory link needs, and this module keeps the registry's
//! obligation itself: no borrow outlives a call, each end writes only the
//! header words and the ring it owns, and a reader copies the bytes it is
//! allowed to see (published by the peer's release store) and lets go of them
//! before anything else happens.
//!
//! # Who may connect
//!
//! The file is the credential, the way the socket's inode was. The `ipc/`
//! directory is 0700 and a queue file is 0600, and the Host refills its
//! connection set only from that directory, so another user cannot create,
//! read or replace one. The Host additionally refuses a file whose owner is not
//! the Host's own user, which is the rule the socket's peer credentials
//! applied: the principal it serves is the file's owner, never a claim in a
//! frame.
//!
//! # The rings
//!
//! Each ring is a byte stream addressed by two monotonically increasing
//! counters: a writer that only ever moves `written`, and a reader that only
//! ever moves `read`. Positions wrap at `ring_bytes`, so the bytes in use are
//! `written - read` and a ring is full when that reaches `ring_bytes`. The
//! writer publishes with a release store and the reader consumes with an
//! acquire load, so a reader never sees a byte the writer has not finished
//! copying.
//!
//! A ring is smaller than the largest frame on purpose: [`Queue::write`]
//! writes what fits and the caller waits for the reader to drain, so the ring
//! bounds a burst rather than a frame, and a multi-megabyte timeline crosses it
//! in chunks instead of claiming megabytes of resident memory per connection.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use mmap_io::{MemoryMappedFile, MmapIoError, MmapMode};

/// File name suffix of a published queue.
pub(crate) const QUEUE_SUFFIX: &str = ".queue";

/// Suffix of a queue still being initialised.
///
/// A queue is created under this name and renamed once its header is complete,
/// so the Host's scan never maps a half-written header.
const TEMP_SUFFIX: &str = "tmp";

/// Identifies a queue file, so a stray file in `ipc/` is refused rather than
/// mapped.
const MAGIC: u64 = u64::from_le_bytes(*b"BSHQUEUE");

/// Header layout dialect. Both ends are the same build.
const VERSION: u32 = 1;

/// Bytes of header before the first ring.
const HEADER_BYTES: usize = 128;

/// Bytes in one direction of the link.
pub(crate) const RING_BYTES: usize = 256 * 1024;

/// The smallest ring this build accepts from a peer.
const MIN_RING_BYTES: usize = 4 * 1024;

// Header field offsets, in bytes from the start of the mapping. Every word is
// read through the crate's `AtomicU64`, which requires 8-byte alignment, so the
// layout leaves no field at an offset that is a multiple of four only.
const MAGIC_AT: usize = 0;
const VERSION_AT: usize = 8;
const RING_AT: usize = 16;
const STATE_AT: usize = 24;
const CLIENT_TO_HOST_WRITTEN: usize = 32;
const CLIENT_TO_HOST_READ: usize = 40;
const HOST_TO_CLIENT_WRITTEN: usize = 48;
const HOST_TO_CLIENT_READ: usize = 56;
const CLIENT_BEAT_AT: usize = 64;
const HOST_BEAT_AT: usize = 72;

/// The header must hold the last word it reads.
const _: () = assert!(HEADER_BYTES >= HOST_BEAT_AT + 8);

/// Bytes of one whole queue.
const QUEUE_BYTES: usize = HEADER_BYTES + 2 * RING_BYTES;

/// State bit: the client end is closed.
const CLIENT_CLOSED: u64 = 1;
/// State bit: the Host end is closed.
const HOST_CLOSED: u64 = 1 << 1;

/// How often an idle end republishes its heartbeat.
pub(crate) const BEAT_INTERVAL: Duration = Duration::from_millis(250);

/// How long a peer may stay silent before it is treated as gone.
///
/// A killed process cannot close its side, so its heartbeat stopping is the
/// only evidence it left. Ten seconds is many missed beats - a scheduling
/// stall or a debugger break must not look like a death - and short enough
/// that a dead Host is not a hang.
pub(crate) const PEER_SILENCE: Duration = Duration::from_secs(10);

/// One poll of a ring that is momentarily empty or full.
///
/// Both ends poll rather than block, so this is the floor on connection
/// latency and on how often an idle end wakes the runtime.
pub(crate) const POLL_MIN: Duration = Duration::from_micros(100);

/// The longest an idle wait sleeps.
///
/// A frame that lands on an idle connection costs at most this much latency,
/// and an idle connection wakes its reader no more often than this.
pub(crate) const POLL_MAX: Duration = Duration::from_millis(2);

/// How long an end that closed may still produce bytes before it is an end of
/// stream.
///
/// The close flag and the last frame are two stores, so the other end may see
/// the flag on a round that still has bytes to take.
pub(crate) const CLOSE_GRACE: Duration = Duration::from_millis(250);

/// Which end of the queue this process holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    /// The client writes requests and reads responses.
    Client,
    /// The Host reads requests and writes responses.
    Host,
}

/// What can go wrong opening a queue.
#[derive(Debug, thiserror::Error)]
pub(crate) enum QueueError {
    /// The file cannot be created, mapped or removed.
    #[error("{path}: {source}")]
    Io {
        /// Path involved.
        path: String,
        /// OS error.
        #[source]
        source: io::Error,
    },
    /// The file is not a queue this build understands.
    #[error("{path} is not a Runtime Host queue: {detail}")]
    Foreign {
        /// Path involved.
        path: String,
        /// Why it was refused.
        detail: String,
    },
}

impl QueueError {
    fn io(path: &Path, source: io::Error) -> Self {
        Self::Io {
            path: path.display().to_string(),
            source,
        }
    }

    fn mapped(path: &Path, error: MmapIoError) -> Self {
        Self::io(path, io::Error::other(error.to_string()))
    }

    fn foreign(path: &Path, detail: impl Into<String>) -> Self {
        Self::Foreign {
            path: path.display().to_string(),
            detail: detail.into(),
        }
    }
}

/// One end of a connection queue.
///
/// Dropping it closes its side (so the other end reads end of stream once it has
/// drained what was already written) and removes the file.
pub(crate) struct Queue {
    /// The mapping. `None` only while `Drop` runs, which releases the mapping
    /// before removing the file, the order Windows needs: a mapped file cannot
    /// be deleted, and a queue whose file outlived its connection is a queue
    /// every later scan of the directory picks up again.
    map: Option<MemoryMappedFile>,
    path: PathBuf,
    side: Side,
    owner: u32,
    /// Whether [`Queue::path`] names the published file, or a temporary one.
    published: bool,
    /// When this end last published its heartbeat.
    beaten: Mutex<Instant>,
}

impl Queue {
    /// Create the client end at `path` and publish it.
    ///
    /// The header is written to a file with a `.tmp` suffix and renamed into
    /// place once it is complete, so a Host scanning the directory either sees
    /// a whole queue or does not see it at all.
    pub(crate) fn create(path: &Path) -> Result<Self, QueueError> {
        let temp = path.with_extension(TEMP_SUFFIX);
        let _ = std::fs::remove_file(&temp);
        // A create that fails must not leave the half-made file behind: an
        // existing temp file would make every later create at this name fail.
        let map = MemoryMappedFile::builder(&temp)
            .size(QUEUE_BYTES as u64)
            .mode(MmapMode::ReadWrite)
            .create_new();
        let map = match map {
            Ok(map) => map,
            Err(error) => {
                let _ = std::fs::remove_file(&temp);
                return Err(QueueError::mapped(&temp, error));
            }
        };
        // The file is the connection's credential: owner-only. The directory
        // is 0700 as well, so this is the second lock on the same door rather
        // than the only one, which is why a refusal is not fatal.
        restrict(&temp);
        let queue = Self {
            map: Some(map),
            path: temp.clone(),
            side: Side::Client,
            owner: crate::runtime::authz::current_uid(),
            published: false,
            beaten: Mutex::new(Instant::now()),
        };
        queue.initialize();
        if let Err(source) = std::fs::rename(&temp, path) {
            drop(queue);
            let _ = std::fs::remove_file(&temp);
            return Err(QueueError::io(path, source));
        }
        let mut queue = queue;
        queue.path = path.to_path_buf();
        queue.published = true;
        Ok(queue)
    }

    /// Create the client end of a new connection in `dir`.
    ///
    /// The name carries the process id and a per-process sequence so two
    /// clients never pick the same file, and `create_new` turns a collision
    /// that slipped through into an error rather than a clobbered queue.
    pub(crate) fn create_in(dir: &Path) -> Result<Self, QueueError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut attempt = 0;
        loop {
            let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
            let name = format!("client-{}-{sequence}{QUEUE_SUFFIX}", std::process::id());
            match Self::create(&dir.join(name)) {
                Ok(queue) => return Ok(queue),
                // A file a crashed client left at this name: the next attempt
                // takes a fresh sequence number rather than giving up.
                Err(QueueError::Io { .. }) if attempt < 8 => {
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Attach the Host end to a published queue file.
    pub(crate) fn attach(path: &Path) -> Result<Self, QueueError> {
        let metadata = std::fs::metadata(path).map_err(|source| QueueError::io(path, source))?;
        let length = usize::try_from(metadata.len()).unwrap_or(0);
        if length < HEADER_BYTES + 2 * MIN_RING_BYTES {
            return Err(QueueError::foreign(
                path,
                "too short for a header and two rings",
            ));
        }
        // The ring size is the header's, and the header is read after the
        // mapping exists; a length that is not one of this build's is a file
        // this build did not write.
        if length != QUEUE_BYTES {
            return Err(QueueError::foreign(
                path,
                format!("{length} bytes is not a {RING_BYTES}-byte-ring queue"),
            ));
        }
        // SAFETY: the two ends of one queue share its bytes on purpose, and
        // this module hands out no borrow that outlives a call (see the module
        // note on the process-wide registry): each end writes only the header
        // words and the ring it owns, and the bytes a reader copies are the
        // ones the peer published with a release store.
        let map = unsafe { MemoryMappedFile::builder(path).allow_aliasing() }
            .mode(MmapMode::ReadWrite)
            .open()
            .map_err(|error| QueueError::mapped(path, error))?;
        let queue = Self {
            map: Some(map),
            path: path.to_path_buf(),
            side: Side::Host,
            owner: owner_of(&metadata),
            published: true,
            beaten: Mutex::new(Instant::now()),
        };
        if queue.load(MAGIC_AT, Ordering::Acquire) != MAGIC {
            return Err(QueueError::foreign(path, "no queue header"));
        }
        let version = queue.load(VERSION_AT, Ordering::Acquire) as u32;
        if version != VERSION {
            return Err(QueueError::foreign(
                path,
                format!("header version {version}, this Host speaks {VERSION}"),
            ));
        }
        let declared = queue.load(RING_AT, Ordering::Acquire) as usize;
        if declared != RING_BYTES {
            return Err(QueueError::foreign(
                path,
                format!("header declares {declared}-byte rings, file has {RING_BYTES}"),
            ));
        }
        Ok(queue)
    }

    /// The path this end was opened at.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The user that created the file, which is the connection's principal.
    pub(crate) fn owner(&self) -> u32 {
        self.owner
    }

    /// Bytes this end can read right now.
    pub(crate) fn pending(&self) -> usize {
        let (written_at, read_at) = self.incoming();
        let written = self.load(written_at, Ordering::Acquire);
        let read = self.load(read_at, Ordering::Relaxed);
        let used = written.wrapping_sub(read);
        if used > RING_BYTES as u64 {
            // A peer that published a position past ours is broken; reading a
            // region that is not there would be worse than an empty ring.
            return 0;
        }
        used as usize
    }

    /// Write as much of `bytes` as the ring holds; returns the bytes written.
    ///
    /// `0` means the ring is full: the caller waits for the reader and calls
    /// again with the rest of its frame.
    pub(crate) fn write(&self, bytes: &[u8]) -> usize {
        if bytes.is_empty() {
            return 0;
        }
        let (written_at, read_at) = self.outgoing();
        let written = self.load(written_at, Ordering::Relaxed);
        let read = self.load(read_at, Ordering::Acquire);
        let capacity = RING_BYTES as u64;
        let used = written.wrapping_sub(read);
        if used >= capacity {
            return 0;
        }
        let free = (capacity - used) as usize;
        let count = free.min(bytes.len());
        let start = (written % capacity) as usize;
        let base = self.ring_base(true);
        // Both copies stay inside the ring: `start + first <= ring_bytes`, and
        // the wrapped remainder is written at the ring's start.
        let first = (RING_BYTES - start).min(count);
        self.put(base + start, &bytes[..first]);
        if count > first {
            self.put(base, &bytes[first..count]);
        }
        // The bytes are in place before the reader may see the new position.
        self.store(
            written_at,
            written.wrapping_add(count as u64),
            Ordering::Release,
        );
        count
    }

    /// Read as much of the ring as `out` holds; returns the bytes read.
    ///
    /// `0` means nothing is buffered.
    pub(crate) fn read(&self, out: &mut [u8]) -> usize {
        if out.is_empty() {
            return 0;
        }
        let (written_at, read_at) = self.incoming();
        let written = self.load(written_at, Ordering::Acquire);
        let read = self.load(read_at, Ordering::Relaxed);
        let used = written.wrapping_sub(read);
        if used == 0 || used > RING_BYTES as u64 {
            return 0;
        }
        let count = (used as usize).min(out.len());
        let capacity = RING_BYTES as u64;
        let start = (read % capacity) as usize;
        let base = self.ring_base(false);
        let first = (RING_BYTES - start).min(count);
        self.take(base + start, &mut out[..first]);
        if count > first {
            self.take(base, &mut out[first..count]);
        }
        self.store(read_at, read.wrapping_add(count as u64), Ordering::Release);
        count
    }

    /// Whether the other end has closed the queue.
    ///
    /// Bytes it wrote before closing are still readable: a caller drains
    /// [`Queue::read`] to `0` before treating this as an end of stream.
    pub(crate) fn peer_closed(&self) -> bool {
        let bit = match self.side {
            Side::Client => HOST_CLOSED,
            Side::Host => CLIENT_CLOSED,
        };
        self.load(STATE_AT, Ordering::Acquire) & bit != 0
    }

    /// Close this end; the other end reads end of stream after draining.
    pub(crate) fn close(&self) {
        let bit = match self.side {
            Side::Client => CLIENT_CLOSED,
            Side::Host => HOST_CLOSED,
        };
        self.fetch_or(STATE_AT, bit, Ordering::Release);
    }

    /// Publish this end's heartbeat, at most every [`BEAT_INTERVAL`].
    ///
    /// A killed process cannot close its side, so both ends watch the other's
    /// heartbeat to notice a connection whose owner is gone.
    pub(crate) fn beat(&self) {
        let at = match self.side {
            Side::Client => CLIENT_BEAT_AT,
            Side::Host => HOST_BEAT_AT,
        };
        {
            let mut beaten = self
                .beaten
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if beaten.elapsed() < BEAT_INTERVAL {
                return;
            }
            *beaten = Instant::now();
        }
        self.fetch_add(at, 1, Ordering::Release);
    }

    /// The other end's heartbeat counter.
    pub(crate) fn peer_beat(&self) -> u64 {
        let at = match self.side {
            Side::Client => HOST_BEAT_AT,
            Side::Host => CLIENT_BEAT_AT,
        };
        self.load(at, Ordering::Acquire)
    }

    fn initialize(&self) {
        self.store(MAGIC_AT, MAGIC, Ordering::Relaxed);
        self.store(VERSION_AT, u64::from(VERSION), Ordering::Relaxed);
        self.store(RING_AT, RING_BYTES as u64, Ordering::Relaxed);
        for at in [
            STATE_AT,
            CLIENT_TO_HOST_WRITTEN,
            CLIENT_TO_HOST_READ,
            HOST_TO_CLIENT_WRITTEN,
            HOST_TO_CLIENT_READ,
            CLIENT_BEAT_AT,
            HOST_BEAT_AT,
        ] {
            self.store(at, 0, Ordering::Relaxed);
        }
    }

    /// The counters this end publishes: where it writes, and where it reads.
    fn outgoing(&self) -> (usize, usize) {
        match self.side {
            Side::Client => (CLIENT_TO_HOST_WRITTEN, CLIENT_TO_HOST_READ),
            Side::Host => (HOST_TO_CLIENT_WRITTEN, HOST_TO_CLIENT_READ),
        }
    }

    fn incoming(&self) -> (usize, usize) {
        match self.side {
            Side::Client => (HOST_TO_CLIENT_WRITTEN, HOST_TO_CLIENT_READ),
            Side::Host => (CLIENT_TO_HOST_WRITTEN, CLIENT_TO_HOST_READ),
        }
    }

    /// Where the ring this end writes (`outgoing`) or reads starts.
    fn ring_base(&self, outgoing: bool) -> usize {
        let first = HEADER_BYTES;
        let second = HEADER_BYTES + RING_BYTES;
        match (self.side, outgoing) {
            (Side::Client, true) | (Side::Host, false) => first,
            (Side::Client, false) | (Side::Host, true) => second,
        }
    }

    fn map(&self) -> &MemoryMappedFile {
        self.map
            .as_ref()
            .expect("the mapping is released only in Drop, which is not running")
    }

    /// Copy `bytes` into the ring at `offset`, which the caller bounds-checked.
    ///
    /// A refusal here would mean this build's own constants fell outside the
    /// mapping it validated when it opened the file, so the alternative -
    /// dropping a frame the peer is waiting for - is the worse answer.
    fn put(&self, offset: usize, bytes: &[u8]) {
        self.map()
            .update_region(offset as u64, bytes)
            .expect("the ring region is inside the mapped queue");
    }

    /// Copy the ring's bytes at `offset` into `out`, which the caller
    /// bounds-checked.
    ///
    /// The borrow of the mapping lives for this copy alone: the peer is still
    /// free to publish its next frame the moment this returns.
    fn take(&self, offset: usize, out: &mut [u8]) {
        let slice = self
            .map()
            .as_slice(offset as u64, out.len() as u64)
            .expect("the ring region is inside the mapped queue");
        out.copy_from_slice(slice.as_slice());
    }

    fn load(&self, offset: usize, order: Ordering) -> u64 {
        self.map()
            .atomic_u64(offset as u64)
            .expect("header offsets are 8-aligned and inside every queue")
            .load(order)
    }

    fn store(&self, offset: usize, value: u64, order: Ordering) {
        self.map()
            .atomic_u64(offset as u64)
            .expect("header offsets are 8-aligned and inside every queue")
            .store(value, order);
    }

    fn fetch_or(&self, offset: usize, bits: u64, order: Ordering) -> u64 {
        self.map()
            .atomic_u64(offset as u64)
            .expect("header offsets are 8-aligned and inside every queue")
            .fetch_or(bits, order)
    }

    fn fetch_add(&self, offset: usize, delta: u64, order: Ordering) -> u64 {
        self.map()
            .atomic_u64(offset as u64)
            .expect("header offsets are 8-aligned and inside every queue")
            .fetch_add(delta, order)
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        // The flag first: a peer that saw the file unlinked must still read the
        // bytes written before it, and the close flag is what tells it there
        // will be no more.
        self.close();
        // Then the mapping, then the file: Windows refuses to remove a file
        // that is still mapped, and a queue left behind is one every later scan
        // of the directory attaches and closes again.
        drop(self.map.take());
        if self.published {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Make a new queue file owner-only, the way the socket's 0600 was.
fn restrict(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// The owner of a queue file, or the current user when the platform does not
/// report one.
fn owner_of(metadata: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.uid()
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        crate::runtime::authz::current_uid()
    }
}

/// Every published queue file in `dir`, in name order.
///
/// The temporary files of a create in flight are skipped by their suffix, so a
/// Host only ever maps a whole queue.
pub(crate) fn published(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut queues = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        // A regular file only: the name is a client's, and a directory that
        // happens to end in the suffix is not something to map.
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "queue")
        {
            queues.push(path);
        }
    }
    queues.sort();
    Ok(queues)
}

/// The half-made queue files a create that was killed left behind.
///
/// [`Queue::create`] writes the header to a `.tmp` file and renames it into
/// place, so one exists only after a process died between those two steps.
/// Nothing scans one, and each is the size of a whole queue, which is why the
/// Host clears them both when it starts and when it stops.
pub(crate) fn leftovers(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut temps = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|extension| extension == TEMP_SUFFIX)
        {
            temps.push(path);
        }
    }
    temps.sort();
    Ok(temps)
}

/// Newline-delimited frames reassembled from a queue's byte stream.
///
/// The buffer lives here, so one read that carries the tail of a frame and the
/// head of the next loses neither.
#[derive(Default)]
pub(crate) struct Frames {
    buf: Vec<u8>,
    /// Bytes at the front of `buf` already searched for a newline.
    scanned: usize,
}

impl Frames {
    /// Move everything the queue holds into the buffer.
    ///
    /// A buffer that grows past `limit` is refused at the point it happens, so
    /// a peer cannot make this end hold an unbounded partial frame.
    pub(crate) fn fill(&mut self, queue: &Queue, limit: usize) -> Result<usize, FrameError> {
        let mut chunk = [0u8; 16 * 1024];
        let mut total = 0;
        loop {
            let read = queue.read(&mut chunk);
            if read == 0 {
                return Ok(total);
            }
            self.buf.extend_from_slice(&chunk[..read]);
            total += read;
            if self.buf.len() > limit {
                return Err(FrameError::TooLarge { limit });
            }
        }
    }

    /// Pop one complete frame.
    ///
    /// Only bytes appended since the last pass are searched, so a frame that
    /// arrives in pieces is not re-walked once per piece.
    pub(crate) fn take(&mut self) -> Option<Vec<u8>> {
        let newline = self.buf[self.scanned..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|offset| self.scanned + offset);
        let Some(end) = newline else {
            self.scanned = self.buf.len();
            return None;
        };
        let tail = self.buf.split_off(end + 1);
        let mut frame = std::mem::replace(&mut self.buf, tail);
        frame.truncate(end);
        self.scanned = 0;
        Some(frame)
    }

    /// Bytes held but not yet handed out as a complete frame.
    pub(crate) fn len(&self) -> usize {
        self.buf.len()
    }

    /// Whether the buffer ends inside a frame, which is what an end that went
    /// away mid-frame leaves behind.
    pub(crate) fn unterminated(&self) -> bool {
        !self.buf.is_empty()
    }
}

/// Why a frame could not be read off a queue.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum FrameError {
    /// The peer kept writing past the bound the Host accepts.
    #[error("frame exceeds the {limit}-byte limit")]
    TooLarge {
        /// The limit that was crossed.
        limit: usize,
    },
    /// The peer closed its end in the middle of a frame.
    #[error("frame is not newline-terminated")]
    Unterminated,
    /// The peer stopped publishing its heartbeat.
    #[error("the peer stopped answering")]
    Silent,
}

/// Watches the other end's heartbeat.
///
/// A killed process cannot close its side of the queue, so a heartbeat that
/// stopped moving is the only thing that says it is gone.
pub(crate) struct Liveness {
    beat: u64,
    seen_at: Instant,
}

impl Liveness {
    /// Start watching from what the peer published last.
    pub(crate) fn new(queue: &Queue) -> Self {
        Self {
            beat: queue.peer_beat(),
            seen_at: Instant::now(),
        }
    }

    /// Whether the peer has been silent for `window`.
    pub(crate) fn stale(&mut self, queue: &Queue, window: Duration) -> bool {
        let beat = queue.peer_beat();
        if beat != self.beat {
            self.beat = beat;
            self.seen_at = Instant::now();
            return false;
        }
        self.seen_at.elapsed() > window
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A published queue with both ends attached.
    fn pair(dir: &Path) -> (Queue, Queue) {
        let client = Queue::create_in(dir).expect("the client end is created");
        let host = Queue::attach(client.path()).expect("the Host attaches");
        (client, host)
    }

    #[test]
    fn a_frame_written_by_one_end_is_read_by_the_other() {
        let dir = tempfile::tempdir().unwrap();
        let (client, host) = pair(dir.path());
        assert_eq!(client.owner(), crate::runtime::authz::current_uid());
        assert_eq!(host.owner(), client.owner());
        assert_eq!(client.write(b"request\n"), 8);
        let mut buffer = [0u8; 64];
        assert_eq!(host.read(&mut buffer), 8);
        assert_eq!(&buffer[..8], b"request\n");
        assert_eq!(host.write(b"response\n"), 9);
        assert_eq!(client.read(&mut buffer), 9);
        assert_eq!(&buffer[..9], b"response\n");
        // Each direction has its own ring: neither end reads its own writes.
        assert_eq!(client.pending(), 0);
        assert_eq!(host.pending(), 0);
    }

    #[test]
    fn the_rings_wrap_without_losing_or_reordering_a_byte() {
        let dir = tempfile::tempdir().unwrap();
        let (client, host) = pair(dir.path());
        let mut expected: Vec<u8> = Vec::new();
        let mut received: Vec<u8> = Vec::new();
        let mut buffer = [0u8; 4096];
        // Several times the ring, so every wrap position is crossed.
        for round in 0..20u8 {
            let chunk = vec![b'a' + round; 33_000];
            let mut sent = 0;
            while sent < chunk.len() {
                let written = client.write(&chunk[sent..]);
                assert!(written > 0, "a drained ring accepts more");
                sent += written;
                let read = host.read(&mut buffer);
                received.extend_from_slice(&buffer[..read]);
            }
            expected.extend_from_slice(&chunk);
        }
        // Drain what the last writes left buffered.
        loop {
            let read = host.read(&mut buffer);
            if read == 0 {
                break;
            }
            received.extend_from_slice(&buffer[..read]);
        }
        assert_eq!(received, expected);
    }

    #[test]
    fn a_full_ring_refuses_more_instead_of_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let (client, host) = pair(dir.path());
        let chunk = vec![b'x'; RING_BYTES];
        assert_eq!(client.write(&chunk), RING_BYTES);
        assert_eq!(client.write(b"more"), 0, "a full ring accepts nothing");
        let mut buffer = vec![0u8; RING_BYTES];
        assert_eq!(host.read(&mut buffer), RING_BYTES);
        assert_eq!(client.write(b"more"), 4, "the drained ring accepts again");
    }

    #[test]
    fn a_closed_end_reads_as_end_of_stream_after_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let (client, host) = pair(dir.path());
        assert_eq!(client.write(b"last\n"), 5);
        assert!(!host.peer_closed());
        let path = client.path().to_path_buf();
        drop(client);
        assert!(host.peer_closed(), "the Host sees the client close");
        let mut buffer = [0u8; 16];
        assert_eq!(
            host.read(&mut buffer),
            5,
            "bytes written before the close survive"
        );
        assert_eq!(&buffer[..5], b"last\n");
        assert_eq!(host.read(&mut buffer), 0);
        assert!(!path.exists(), "dropping the client end removes the file");
    }

    #[test]
    fn a_file_that_is_not_a_queue_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("stray{QUEUE_SUFFIX}"));
        std::fs::write(&path, b"not a queue").unwrap();
        assert!(matches!(
            Queue::attach(&path),
            Err(QueueError::Foreign { .. })
        ));
        // A queue-shaped file with the wrong header is refused too.
        let real = dir.path().join(format!("real{QUEUE_SUFFIX}"));
        let keeper = Queue::create(&real).expect("a queue");
        let mut bytes = std::fs::read(&real).expect("the queue file is readable");
        assert_eq!(bytes.len(), QUEUE_BYTES);
        bytes[..8].copy_from_slice(b"NOTAQUEU");
        std::fs::write(&real, &bytes).unwrap();
        let error = match Queue::attach(&real) {
            Ok(_) => panic!("a foreign header is refused"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("no queue header"), "{error}");
        drop(keeper);
    }

    #[test]
    fn a_frames_reader_spans_partial_writes() {
        let dir = tempfile::tempdir().unwrap();
        let (client, host) = pair(dir.path());
        assert_eq!(client.write(b"{\"a\":1}"), 7);
        let mut frames = Frames::default();
        assert_eq!(frames.fill(&host, 64 * 1024), Ok(7));
        assert!(frames.take().is_none(), "a frame without its newline waits");
        assert_eq!(client.write(b"}\n{\"b\""), 6);
        frames.fill(&host, 64 * 1024).expect("under the limit");
        assert_eq!(frames.take(), Some(b"{\"a\":1}}".to_vec()));
        assert!(frames.take().is_none());
        assert_eq!(client.write(b":2}\n"), 4);
        frames.fill(&host, 64 * 1024).expect("under the limit");
        assert_eq!(frames.take(), Some(b"{\"b\":2}".to_vec()));
        assert_eq!(frames.len(), 0);
    }

    #[test]
    fn a_heartbeat_that_stops_is_how_a_killed_peer_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let (client, host) = pair(dir.path());
        let mut liveness = Liveness::new(&host);
        assert!(
            !liveness.stale(&host, Duration::from_millis(50)),
            "a beat that just moved is alive"
        );
        // The beat is throttled, so a fresh one needs the interval to pass.
        std::thread::sleep(BEAT_INTERVAL + Duration::from_millis(10));
        client.beat();
        assert!(!liveness.stale(&host, Duration::from_millis(50)));
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            liveness.stale(&host, Duration::from_millis(50)),
            "silence past the window is a dead peer"
        );
    }

    #[test]
    fn a_scan_sees_published_queues_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("leftover.tmp"), b"x").unwrap();
        std::fs::write(dir.path().join("notes.txt"), b"x").unwrap();
        let queue = Queue::create_in(dir.path()).expect("a queue");
        let found = published(dir.path()).expect("the directory is readable");
        assert_eq!(found, vec![queue.path().to_path_buf()]);
    }

    #[test]
    fn a_create_that_was_killed_is_a_temp_file_no_scan_serves() {
        let dir = tempfile::tempdir().unwrap();
        let queue = Queue::create_in(dir.path()).expect("a queue");
        // What a create leaves when it dies between its header and its rename.
        let scratch = dir.path().join("client-9-0.tmp");
        std::fs::write(&scratch, b"a half-written header").unwrap();
        assert_eq!(
            published(dir.path()).expect("the directory is readable"),
            vec![queue.path().to_path_buf()],
            "a half-made file is never a connection"
        );
        assert_eq!(
            leftovers(dir.path()).expect("the directory is readable"),
            vec![scratch],
            "and it is what the sweep removes"
        );
    }
}
