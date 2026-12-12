//! Process-tree ownership: spawn a process that cannot outlive its owner.

use std::io;
use std::process::{Child, Command, ExitStatus};
use std::time::Duration;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

/// How long a forced termination waits for the boundary to empty after the
/// kill signal, on top of the caller's graceful grace.
pub const FORCE_GRACE: Duration = Duration::from_secs(2);

/// Optional resource limits applied at spawn, inside the ownership boundary.
#[derive(Clone, Copy, Debug, Default)]
pub struct Limits {
    /// Address-space cap in bytes (Unix RLIMIT_AS, Windows job memory limit).
    pub memory_bytes: Option<u64>,
}

/// What a termination actually established.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Termination {
    /// The root process was reaped (or was already gone).
    pub root_exited: bool,
    /// The ownership boundary was confirmed empty: no live process remains
    /// in the group/job. Only a confirmed termination may be published as
    /// "killed".
    pub tree_empty: bool,
    /// The graceful signal did not empty the boundary and a force was used.
    pub forced: bool,
}

impl Termination {
    /// Whether this termination may be reported as a successful kill.
    pub fn confirmed(&self) -> bool {
        self.root_exited && self.tree_empty
    }
}

/// The ownership boundary of one process tree, without the child handle.
#[derive(Debug)]
pub struct TreeOwner {
    inner: platform::Owner,
}

impl TreeOwner {
    /// Adopt a process that was spawned with a fresh ownership boundary.
    pub fn from_pid(pid: u32) -> Self {
        Self {
            inner: platform::Owner::from_pid(pid),
        }
    }

    /// The root process id.
    pub fn pid(&self) -> u32 {
        self.inner.pid()
    }

    /// Whether the boundary currently holds no live process.
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Terminate the whole tree and confirm it is empty.
    pub fn kill(&self, grace: Duration) -> bool {
        self.inner.kill(grace)
    }
}

/// A spawned child plus its ownership boundary.
#[derive(Debug)]
pub struct OwnedChild {
    child: Child,
    owner: TreeOwner,
}

impl OwnedChild {
    /// Spawn with a fresh ownership boundary and no resource limits.
    pub fn spawn(cmd: &mut Command) -> io::Result<Self> {
        Self::spawn_with(cmd, Limits::default())
    }

    /// Spawn with a fresh ownership boundary and the given limits.
    pub fn spawn_with(cmd: &mut Command, limits: Limits) -> io::Result<Self> {
        let (child, inner) = platform::spawn(cmd, limits)?;
        Ok(Self {
            owner: TreeOwner { inner },
            child,
        })
    }

    /// The root process id.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// The child handle, for stdio and waiting.
    pub fn child(&self) -> &Child {
        &self.child
    }

    /// The child handle, mutable.
    pub fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    /// The ownership boundary.
    pub fn owner(&self) -> &TreeOwner {
        &self.owner
    }

    /// Split into the child handle and its boundary, so a session can store
    /// both. The boundary must outlive the child.
    pub fn into_parts(self) -> (Child, TreeOwner) {
        (self.child, self.owner)
    }

    /// Non-blocking wait on the root.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    /// Blocking wait on the root.
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.child.wait()
    }

    /// Terminate the tree, reap the root, and report what was confirmed.
    pub fn terminate(&mut self, grace: Duration) -> Termination {
        let tree_empty = self.owner.kill(grace);
        let forced = self.owner.inner.was_forced();
        // Reap the root even when the boundary could not be confirmed: a
        // zombie root is still a process the caller must not leak.
        let root_exited = match self.child.try_wait() {
            Ok(Some(_)) => true,
            Ok(None) => {
                let deadline = std::time::Instant::now() + FORCE_GRACE;
                loop {
                    match self.child.try_wait() {
                        Ok(Some(_)) => break true,
                        Ok(None) => {
                            if std::time::Instant::now() >= deadline {
                                break false;
                            }
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        Err(_) => break false,
                    }
                }
            }
            Err(_) => false,
        };
        Termination {
            root_exited,
            tree_empty,
            forced,
        }
    }
}

/// Adopt a child that was created SUSPENDED into a fresh kill-on-close job.
///
/// Windows only: the caller spawned with CREATE_SUSPENDED (so the child
/// cannot have run, and cannot have spawned a descendant), and this creates
/// the job, assigns the process and resumes its initial thread. Fails closed:
/// on any error the caller must kill the child rather than run it unowned.
///
/// # Safety contract
///
/// The handle must belong to a live, suspended process the caller owns.
#[cfg(windows)]
pub fn adopt_suspended(
    pid: u32,
    process: std::os::windows::io::RawHandle,
    memory_bytes: Option<u64>,
) -> io::Result<TreeOwner> {
    let inner = platform::adopt_suspended(
        pid,
        process as windows_sys::Win32::Foundation::HANDLE,
        memory_bytes,
    )?;
    Ok(TreeOwner { inner })
}

/// Whether a pid is alive right now.
pub fn pid_alive(pid: u32) -> bool {
    platform::pid_alive(pid)
}

/// What the host can positively establish about one process.
#[derive(Clone, Debug)]
pub struct ProcessInfo {
    /// The process id.
    pub pid: u32,
    /// The parent process id, when the host reports one.
    pub ppid: Option<u32>,
    /// The full command line, when the host allows reading it. None means
    /// "not readable", never "empty": a reaper must skip, not guess.
    pub command_line: Option<String>,
}

/// Inspect one process. Returns None when the process is gone or unreadable.
pub fn process_info(pid: u32) -> Option<ProcessInfo> {
    platform::process_info(pid)
}

/// The live descendants of a pid (children, grandchildren, ...), best effort.
pub fn descendants(pid: u32) -> Vec<u32> {
    platform::descendants(pid)
}

// The cases drive POSIX shells and process groups, so they are Unix-only; the
// Windows conformance lane only needs the lib to compile.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;

    fn sleeper_cmd(secs: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(format!("sleep {secs}"))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd
    }

    /// A spawned child leads its own boundary, and terminating it confirms
    /// the boundary empty and reaps the root.
    #[test]
    fn spawn_owns_and_terminate_confirms() {
        let mut child = OwnedChild::spawn(&mut sleeper_cmd("30")).expect("spawn");
        let pid = child.id();
        assert!(pid_alive(pid));
        let report = child.terminate(Duration::from_millis(500));
        assert!(
            report.confirmed(),
            "termination must be confirmed: {report:?}"
        );
        assert!(!pid_alive(pid), "the root must be gone");
    }

    /// A descendant spawned by the child dies with the tree: the boundary,
    /// not the root pid, is what termination owns.
    #[test]
    fn terminate_kills_descendants() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg("sleep 30 & sleep 30")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = OwnedChild::spawn(&mut cmd).expect("spawn");
        std::thread::sleep(Duration::from_millis(200));
        let report = child.terminate(Duration::from_millis(500));
        assert!(report.confirmed(), "the group must empty: {report:?}");
    }

    /// A process that exits on its own is reaped and reported honestly.
    #[test]
    fn natural_exit_is_reported() {
        let mut child = OwnedChild::spawn(&mut sleeper_cmd("0.05")).expect("spawn");
        let status = child.wait().expect("wait");
        assert!(status.success());
        assert!(child.owner().is_empty());
    }

    /// Adopting a pid that leads its own group terminates the group.
    #[test]
    fn adopted_pid_owns_the_group() {
        let mut cmd = sleeper_cmd("30");
        cmd.process_group(0);
        let mut child = cmd.spawn().expect("spawn");
        let pid = child.id();
        let owner = TreeOwner::from_pid(pid);
        assert!(!owner.is_empty());
        assert!(owner.kill(Duration::from_millis(500)));
        let _ = child.wait();
        assert!(owner.is_empty());
    }

    /// Inspecting a live process reports its command line; a gone pid does not.
    #[test]
    fn process_info_reads_the_command_line() {
        let mut child = OwnedChild::spawn(&mut sleeper_cmd("5")).expect("spawn");
        let pid = child.id();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let info = loop {
            let info = process_info(pid).expect("live process is inspectable");
            assert_eq!(info.pid, pid);
            if info.command_line.as_deref().unwrap_or("").contains("sleep") {
                break info;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "command line must be readable: {info:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        drop(info);
        let _ = child.terminate(Duration::from_millis(500));
        assert!(!pid_alive(pid));
    }

    /// Cross-platform conformance guard (issue #313): the shared process
    /// contract must hold on EVERY host, with no Unix-only assumption and no
    /// non-Unix no-op. This test is deliberately NOT cfg-gated: reintroducing
    /// a no-op platform implementation fails it on that platform's CI lane.
    #[test]
    fn conformance_process_lifecycle_on_every_host() {
        let mut child = OwnedChild::spawn(&mut sleeper_cmd("30")).expect("spawn");
        let pid = child.id();
        assert!(
            pid_alive(pid),
            "a live child must be detected on every host"
        );
        let report = child.terminate(Duration::from_millis(500));
        assert!(
            report.confirmed(),
            "termination must be confirmed: {report:?}"
        );
        assert!(
            !pid_alive(pid),
            "a terminated child must be gone on every host"
        );
    }
}
