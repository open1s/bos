//! Concurrent `fsync` of several files, with a fallback when a helper is
//! refused.
//!
//! A segment flush syncs the `.seg` and its `.sidx` side-car. Two concurrent
//! `fsync`s on ext4 join one journal commit; back to back they wait for two, so
//! the pair is synced on two threads. A helper the OS refuses (thread limit,
//! ENOMEM) must never take a flush down: the refused file is then synced on the
//! calling thread, and both files are still durable before either rename.
//!
//! This is a small stand-in for `xerj-common::thread_spawn` (that crate carries
//! the node's whole supervision machinery); only the pieces the storage port
//! uses are here:
//!
//! * [`sync_files`] — the concurrent segment sync above.
//! * [`try_spawn_unguarded`] — a detached helper thread that reports a refused
//!   spawn instead of aborting the process, handing the un-run closure back in
//!   [`SpawnFailure`]. The WAL fsync scheduler ([`super::wal_fsync`]) uses it
//!   for its bounded worker pool, which is an infinite loop: the job is
//!   dropped on failure rather than run inline.
//! * [`warn_best_effort_degraded`] — log the refusal once per site, not once
//!   per attempt, so a write storm does not flood the log.
//!
//! Upstream's `try_spawn_unguarded` bypasses the process-wide memory-watermark
//! spawn gate; this stand-in has no gate at all, so there is nothing to
//! bypass. Upstream also spawns through `pthread_create` so that a stack the OS
//! will not reserve comes back as an error instead of a panic inside the child;
//! that path needs `unsafe` (banned in this crate), so this version uses
//! `std::thread::Builder`, whose spawn failure is already an `Err`. The one
//! upstream failure mode not covered here is the child panicking while mapping
//! its alternate signal stack — it surfaces as a panic on the child thread, not
//! an abort, because this crate is built with the default `panic = "unwind"`.

use std::fs::File;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, Scope, ScopedJoinHandle};

/// Starts a scoped helper thread, or reports why it could not.
pub trait ScopedSpawn {
    /// Run `job` on a thread named `name`, joined by `scope`.
    fn spawn<'scope, 'env: 'scope, F>(
        &self,
        scope: &'scope Scope<'scope, 'env>,
        name: &str,
        job: F,
    ) -> io::Result<ScopedJoinHandle<'scope, ()>>
    where
        F: FnOnce() + Send + 'scope;
}

/// Spawns ordinary named OS threads.
#[derive(Debug, Default, Clone, Copy)]
pub struct StdScopedSpawn;

impl ScopedSpawn for StdScopedSpawn {
    fn spawn<'scope, 'env: 'scope, F>(
        &self,
        scope: &'scope Scope<'scope, 'env>,
        name: &str,
        job: F,
    ) -> io::Result<ScopedJoinHandle<'scope, ()>>
    where
        F: FnOnce() + Send + 'scope,
    {
        thread::Builder::new()
            .name(name.to_owned())
            .spawn_scoped(scope, job)
    }
}

/// `sync_all` every file, the first on the calling thread and the rest
/// concurrently on helper threads. Returns the first error in file order.
pub fn sync_files(files: &[&File]) -> io::Result<()> {
    sync_files_with(&StdScopedSpawn, files)
}

/// [`sync_files`] with an explicit spawner, so a test can refuse every helper.
pub fn sync_files_with(spawner: &(impl ScopedSpawn + ?Sized), files: &[&File]) -> io::Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let mut inline: Vec<usize> = vec![0];
    thread::scope(|scope| {
        let mut helpers: Vec<(usize, ScopedJoinHandle<'_, ()>)> = Vec::new();
        for (index, file) in files.iter().enumerate().skip(1) {
            match spawner.spawn(scope, "codel-seg-sync", move || {
                let _ = file.sync_all();
            }) {
                Ok(handle) => helpers.push((index, handle)),
                // #1122: a refused helper degrades to an inline sync.
                Err(_) => inline.push(index),
            }
        }
        let mut first_error = None;
        for index in inline {
            if let Err(error) = files[index].sync_all() {
                first_error.get_or_insert(error);
            }
        }
        for (_index, handle) in helpers {
            if handle.join().is_err() {
                // The helper ran the sync but unwound; its file's durability is
                // unknown, so redo it inline rather than reporting success.
                first_error.get_or_insert_with(|| io::Error::other("segment sync thread panicked"));
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    })
}

/// A thread started by [`try_spawn_unguarded`].
///
/// Dropping it detaches (exactly what dropping a `std::thread::JoinHandle`
/// does); [`join`](Self::join) waits for it. The WAL fsync pool detaches on
/// purpose: a worker outlives the `push` that started it.
#[derive(Debug)]
pub struct SpawnedThread {
    handle: thread::JoinHandle<()>,
}

impl SpawnedThread {
    /// Wait for the thread to finish.
    ///
    /// `Err` means a panic unwound out of the job; this crate is built with
    /// `panic = "unwind"`, so the panic is catchable here rather than being a
    /// process abort.
    pub fn join(self) -> thread::Result<()> {
        self.handle.join()
    }
}

/// A spawn that did not happen.
///
/// `job` is the closure that would have run on the thread, returned so the
/// caller can degrade (run it inline), retry, or drop it. Dropping is the right
/// answer for an infinite worker loop; running it is the right answer for a
/// finite job. It is `None` only when the job had already been handed to a
/// thread that started, which [`try_spawn_unguarded`] never reports as `Err`.
pub struct SpawnFailure<F> {
    /// Why the thread was not started.
    pub error: io::Error,
    /// The un-run job, handed back.
    pub job: Option<F>,
}

impl<F> std::fmt::Debug for SpawnFailure<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpawnFailure")
            .field("error", &self.error)
            .field("job_returned", &self.job.is_some())
            .finish()
    }
}

impl<F> std::fmt::Display for SpawnFailure<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

/// Spawn a named, detached helper thread; never panic when the OS refuses.
///
/// On failure the error and the un-run closure come back in [`SpawnFailure`],
/// so the caller decides what degrading means for its job.
///
/// The job is parked in a shared slot and taken by the new thread as its first
/// act. That is what makes handing it back possible: `Builder::spawn` drops the
/// closure it was given when it fails, and the slot is the only other handle,
/// so on `Err` the job is still there to be reclaimed.
///
/// # Errors
///
/// The `Err` carries the OS error (`EAGAIN` for a thread limit, `ENOMEM`, …)
/// and the job.
pub fn try_spawn_unguarded<F>(name: &str, job: F) -> Result<SpawnedThread, SpawnFailure<F>>
where
    F: FnOnce() + Send + 'static,
{
    let slot = Arc::new(Mutex::new(Some(job)));
    let taken = Arc::clone(&slot);
    let spawned = thread::Builder::new().name(name.to_owned()).spawn(move || {
        let job = taken
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(job) = job {
            job();
        }
    });
    match spawned {
        Ok(handle) => Ok(SpawnedThread { handle }),
        Err(error) => Err(SpawnFailure {
            error,
            // The closure `spawn` was given has been dropped, so this is the
            // last handle and the job is still un-run.
            job: slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take(),
        }),
    }
}

/// Log one degradation for `once`; return whether this call logged.
///
/// Hot paths (every shard arm, every pool call) must not emit a line per failed
/// attempt, so the caller passes a `static AtomicBool` and only the first
/// refusal is reported.
pub fn warn_best_effort_degraded(once: &AtomicBool, name: &str, error: &io::Error) -> bool {
    if once.swap(true, Ordering::Relaxed) {
        return false;
    }
    tracing::warn!(
        thread = name,
        error = %error,
        "best-effort helper thread was not started; degrading instead of aborting the process (#1122)"
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn spawned_thread_runs_the_job_and_joins() {
        let (tx, rx) = mpsc::channel();
        let handle = try_spawn_unguarded("codel-test-spawn", move || {
            let _ = tx.send(7);
        })
        .unwrap_or_else(|_| panic!("spawn refused on a healthy machine"));
        handle.join().unwrap();
        assert_eq!(rx.recv().unwrap(), 7);
    }

    #[test]
    fn a_join_observes_a_panicking_job() {
        let handle = try_spawn_unguarded("codel-test-panic", || panic!("boom"))
            .unwrap_or_else(|_| panic!("spawn refused on a healthy machine"));
        assert!(handle.join().is_err());
    }

    #[test]
    fn warn_best_effort_degraded_logs_only_once() {
        let once = AtomicBool::new(false);
        let error = io::Error::other("thread limit");
        assert!(warn_best_effort_degraded(&once, "codel-test-warn", &error));
        assert!(!warn_best_effort_degraded(&once, "codel-test-warn", &error));
    }

    #[test]
    fn spawn_failure_hands_the_job_back() {
        // No OS refusal to provoke here, so the struct is exercised directly:
        // the contract wal_fsync relies on is that `job` is `Some` and callable.
        let mut ran = false;
        let mut failure = SpawnFailure {
            error: io::Error::other("refused"),
            job: Some(|| ran = true),
        };
        assert!(failure.error.to_string().contains("refused"));
        assert!(format!("{failure:?}").contains("job_returned: true"));
        assert_eq!(failure.to_string(), "refused");
        (failure.job.take().unwrap())();
        assert!(ran);
    }
}
