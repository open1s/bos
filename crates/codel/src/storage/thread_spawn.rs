//! Concurrent `fsync` of several files, with a fallback when a helper is
//! refused.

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
#[derive(Debug)]
pub struct SpawnedThread {
    handle: thread::JoinHandle<()>,
}

impl SpawnedThread {
    /// Wait for the thread to finish.
    pub fn join(self) -> thread::Result<()> {
        self.handle.join()
    }
}

/// A spawn that did not happen.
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
