//! The engine's guardian: the process that stops a browser its owner could not.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::reap;

/// The argument that selects this binary's guardian mode.
pub(crate) const MODE_ARG: &str = crate::ENGINE_GUARDIAN_ARG;

/// How long a launch waits for a guardian to report that it is watching.
const READY_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a guardian that was told to go gets before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(4);

/// The gap between the table reads that settle a crashed launch.
const SETTLE_STEP: Duration = Duration::from_millis(120);

/// How many clean reads settle the launch; more than one, for [`SETTLE_STEP`].
const SETTLE_CLEAN_READS: usize = 2;

/// The cap on settle rounds, so a table that keeps naming stops.
const SETTLE_ROUNDS: usize = 4;

/// Whether this process starts guardians at all.
static ENABLED: AtomicBool = AtomicBool::new(false);

/// Start guardians for the engines this process launches.
pub(crate) fn enable() {
    ENABLED.store(true, Ordering::SeqCst);
}

/// Whether guardians are on for this process.
pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed) && !cfg!(windows)
}

/// A running guardian and the owner's end of its death pipe.
#[derive(Debug)]
pub(crate) struct Guardian {
    /// The pipe the guardian blocks on. Dropping it is the owner saying
    /// goodbye: the guardian then stops the launch and exits by itself.
    pipe: Option<ChildStdin>,
    /// The guardian process.
    child: Option<Child>,
}

impl Guardian {
    /// Start a guardian for `profile`, when this process runs guardians at all.
    pub(crate) fn start(profile: &Path) -> Option<Self> {
        if !enabled() {
            return None;
        }
        let exe = std::env::current_exe().ok()?;
        Self::start_with(profile, &exe)
    }

    /// Start a guardian by running `exe` in its guardian mode.
    pub(crate) fn start_with(profile: &Path, exe: &Path) -> Option<Self> {
        let marker = reap::marker_of(profile)?;
        let mut command = Command::new(exe);
        command
            .arg(MODE_ARG)
            .arg(&marker)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn().ok()?;
        let pipe = child.stdin.take();
        let said_ready = child.stdout.take().is_some_and(wait_ready);
        if !said_ready || pipe.is_none() {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        Some(Self {
            pipe,
            child: Some(child),
        })
    }

    /// The guardian's pid, for a caller that wants to name it in a log.
    #[cfg(test)]
    pub(crate) fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// Tell the guardian the owner is done and make sure it is gone.
    pub(crate) fn stop(&mut self) {
        drop(self.pipe.take());
        let Some(mut child) = self.child.take() else {
            return;
        };
        let deadline = Instant::now() + STOP_GRACE;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => break,
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for Guardian {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Wait for the guardian's one-line readiness report.
fn wait_ready(mut stdout: ChildStdout) -> bool {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = [0_u8; 64];
        let _ = sender.send(stdout.read(&mut line).is_ok_and(|read| read > 0));
    });
    receiver.recv_timeout(READY_TIMEOUT).unwrap_or(false)
}

/// The guardian's own entry point: run until the owner is gone, then reap.
pub(crate) fn run(args: &[String]) -> i32 {
    let Some(marker) = args.first() else {
        eprintln!("bsh: {MODE_ARG} needs the marker of the launch it watches");
        return 2;
    };
    let Some(profile) = marker_profile(marker) else {
        eprintln!("bsh: {MODE_ARG} was given a name that is not an engine marker");
        return 2;
    };
    {
        use std::io::Write;
        let mut out = std::io::stdout();
        if out.write_all(b"ready\n").and_then(|_| out.flush()).is_err() {
            return 1;
        }
    }
    watch(&mut std::io::stdin(), marker, &profile)
}

/// The profile path a marker names, when the marker is one of this build's.
fn marker_profile(marker: &str) -> Option<PathBuf> {
    let profile = std::env::temp_dir().join(marker);
    reap::marker_of(&profile)?;
    Some(profile)
}

/// Block until the owner's pipe closes, then stop the launch it watched.
pub(crate) fn watch(pipe: &mut impl Read, marker: &str, profile: &Path) -> i32 {
    let mut buffer = [0_u8; 256];
    loop {
        match pipe.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(_) => continue,
        }
    }
    let stopped = settle_and_stop(profile);
    if stopped.clean {
        reap::remove_profile(profile);
        return 0;
    }
    eprintln!(
        "bsh: the engine guardian could not stop process(es) {:?} naming {marker}; the next start claims them",
        stopped.left
    );
    1
}

/// Stop every process naming `profile`, and keep looking while the launch could
/// still be arriving.
fn settle_and_stop(profile: &Path) -> reap::ProfileKill {
    let mut report = reap::ProfileKill::default();
    let mut clean_reads = 0_usize;
    for round in 0..=SETTLE_ROUNDS {
        let pass = reap::kill_profile_holders(profile, &reap::SystemProcesses, reap::TERM_GRACE);
        report.killed.extend(pass.killed);
        report.left = pass.left;
        report.clean = pass.clean;
        clean_reads = if pass.clean { clean_reads + 1 } else { 0 };
        if clean_reads >= SETTLE_CLEAN_READS || round == SETTLE_ROUNDS {
            return report;
        }
        std::thread::sleep(SETTLE_STEP);
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn scratch(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("bsh-guardian-test-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    }

    /// A real process naming `profile` as its `--user-data-dir`, the way the
    /// engine does.
    fn spawn_engine(profile: &Path) -> std::process::Child {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("while :; do sleep 1; done")
            .arg("sh")
            .arg(format!("--user-data-dir={}", profile.display()));
        command.spawn().expect("a marked sleeper")
    }

    /// Block until the OS exposes `token` in the pid's argv.
    fn wait_for_argv(pid: u32, token: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let argv = hostkit::proc::process_info(pid)
                .and_then(|info| info.command_line)
                .unwrap_or_default();
            if argv.contains(token) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("pid {pid} never reported {token} in its argv");
    }

    fn wait_for_exit(child: &mut std::process::Child) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if child.try_wait().expect("wait").is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("the child did not exit");
    }

    /// The death pipe's EOF is the owner's death, whatever ended the owner.
    #[test]
    fn the_end_of_the_owners_pipe_stops_the_whole_engine_tree() {
        let root = scratch("eof");
        let marker = reap::new_marker(1);
        let profile = root.join(&marker);
        std::fs::create_dir_all(&profile).expect("a profile");
        let mut engine = spawn_engine(&profile);
        let engine_pid = engine.id();
        wait_for_argv(
            engine_pid,
            &format!("--user-data-dir={}", profile.display()),
        );

        // An empty reader is an owner that is already gone.
        let code = watch(&mut &b""[..], &marker, &profile);
        assert_eq!(code, 0, "a clean reap reports clean");
        wait_for_exit(&mut engine);
        assert!(
            !profile.exists(),
            "nothing names the profile, so the guardian reclaims it"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A crash in the fork-to-exec window: the owner is gone before its engine
    /// has a command line of its own.
    #[cfg(unix)]
    #[test]
    fn an_engine_that_arrives_after_the_owner_died_is_still_stopped() {
        let root = scratch("late");
        let marker = reap::new_marker(4);
        let profile = root.join(&marker);
        std::fs::create_dir_all(&profile).expect("a profile");
        // A socket pair stands in for the death pipe: dropping the owner's end
        // is the EOF a SIGKILLed owner's file table produces.
        let (owner, pipe) = std::os::unix::net::UnixStream::pair().expect("a pipe");
        let watched = profile.clone();
        let watched_marker = marker.clone();
        let guardian = std::thread::spawn(move || {
            let mut pipe = pipe;
            watch(&mut pipe, &watched_marker, &watched)
        });
        drop(owner);
        // Long enough for the guardian's first read to see no engine, short
        // enough to stay inside its settle.
        std::thread::sleep(Duration::from_millis(40));
        let mut engine = spawn_engine(&profile);

        let code = guardian.join().expect("the guardian thread");
        assert_eq!(code, 0, "the settled launch is reaped clean");
        wait_for_exit(&mut engine);
        assert!(
            !profile.exists(),
            "a confirmed tree takes the profile with it"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn an_unready_guardian_is_killed_and_reported_as_absent() {
        let root = scratch("unready");
        let marker = reap::new_marker(2);
        let profile = root.join(&marker);
        std::fs::create_dir_all(&profile).expect("a profile");
        // `/bin/sh` cannot answer this argv (an unknown `--engine-guardian`),
        // so it exits without writing the readiness line.
        let guardian = Guardian::start_with(&profile, Path::new("/bin/sh"));
        assert!(
            guardian.is_none(),
            "a guardian that never watched is never installed"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An installed guardian is told to go, and really goes.
    #[cfg(unix)]
    #[test]
    fn an_installed_guardian_exits_when_the_owner_closes_its_end() {
        let root = scratch("stop");
        let marker = reap::new_marker(3);
        let profile = root.join(&marker);
        std::fs::create_dir_all(&profile).expect("a profile");
        // A stand-in for this binary's guardian mode: it says ready, then
        // blocks on its stdin exactly as the real one does.
        let script = root.join("guardian.sh");
        std::fs::write(&script, "#!/bin/sh\necho ready\ncat > /dev/null\n")
            .expect("a guardian script");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("an executable script");
        }
        let mut guardian = Guardian::start_with(&profile, &script).expect("a watching guardian");
        let pid = guardian.pid().expect("a pid");
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            hostkit::proc::pid_alive(pid),
            "the guardian waits while the owner still holds the pipe"
        );
        // The shutdown path: the owner's end closes and the guardian ends itself.
        guardian.stop();
        assert!(
            !hostkit::proc::pid_alive(pid),
            "a stopped guardian may not outlive the launch"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The exit sweep is bounded to THIS pid's launches.
    #[test]
    fn the_exit_sweep_owns_its_pid_and_nothing_else() {
        let root = scratch("ownership");
        let mine = reap::launcher_prefix(424_242);
        let neighbour = reap::launcher_prefix(424_2424);
        let mine_marker = format!("{mine}123-1");
        let neighbour_marker = format!("{neighbour}123-1");
        let mut owned = spawn_engine(&root.join(&mine_marker));
        let mut foreign = spawn_engine(&root.join(&neighbour_marker));
        let owned_pid = owned.id();
        let foreign_pid = foreign.id();
        wait_for_argv(
            owned_pid,
            &format!("--user-data-dir={}", root.join(&mine_marker).display()),
        );
        wait_for_argv(
            foreign_pid,
            &format!("--user-data-dir={}", root.join(&neighbour_marker).display()),
        );

        let kill =
            reap::kill_token_holders(&mine, &reap::SystemProcesses, Duration::from_millis(200));
        assert!(kill.clean, "{kill:?}");
        assert_eq!(
            kill.killed,
            vec![owned_pid],
            "only this pid's launch: {kill:?}"
        );
        wait_for_exit(&mut owned);
        assert!(
            hostkit::proc::pid_alive(foreign_pid),
            "a neighbouring pid's launch must never be signalled"
        );
        let _ = foreign.kill();
        let _ = foreign.wait();
        let _ = std::fs::remove_dir_all(&root);
    }
}
