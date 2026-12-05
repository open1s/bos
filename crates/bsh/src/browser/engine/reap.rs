//! Reaping an engine process a crashed session left behind.
//!
//! # The problem this closes
//!
//! Chromium has no parent-death signal: when bsh is killed with SIGKILL (or
//! SIGTERM it cannot handle), the browser child keeps running, invisible, until
//! the machine reboots. `Drop` is a good citizen and cannot run on SIGKILL, so
//! the only reliable answer is at the NEXT start: find the child, prove it is
//! ours, and kill it.
//!
//! # How a child is identified
//!
//! Every child is launched with its own storage directory, and that directory's
//! name is the marker:
//!
//! ```text
//! bsh-browser-<pid>-<nanos>-<seq>
//! ```
//!
//! The marker is therefore in the child's argv (`--user-data-dir=<marker>`), and
//! the same name is written to a pidfile under this instance's data directory.
//! A pidfile records the pid and the marker.
//!
//! # The second record: the profile directory itself
//!
//! A pidfile only helps when a FUTURE process scans the directory it was
//! written to. A caller that keeps its bookkeeping in a scratch directory hands
//! recovery records to a directory nobody scans again, so a child whose
//! launcher died is orphaned with no record any later process will ever read.
//! The storage directory is the record that needs no registry: it is created in
//! the OS temp directory by every launch, its name IS the marker, and the
//! child's argv points at it. [`sweep_profiles`] adopts an engine from that
//! directory, which is what makes the residue of ANY launcher - a crashed
//! window, a killed test, a scratch state directory - recoverable.
//!
//! # What may be killed
//!
//! Never a process this code cannot POSITIVELY identify. A candidate is killed
//! only when ALL of these hold:
//!
//! 1. the pidfile parses, names a pid above 1, and its marker equals the
//!    marker in its file name (the pidfile index is not trusted to invent one);
//! 2. the process's parent is 1 - it really is an orphan;
//! 3. its own argv (read from the OS, not from the pidfile) contains the marker.
//!
//! A swept process must hold all of:
//!
//! 1. its argv names a profile directory directly under the OS temp directory
//!    whose name is a marker of this build (`bsh-browser-<pid>-<nanos>-<seq>`),
//!    so a profile anywhere else (the reader's own Chrome, another tool) is
//!    never a candidate;
//! 2. its parent is 1 - it really is an orphan;
//! 3. the process table could be read at all: a table that cannot be listed is
//!    never evidence that a profile has no engine.
//!
//! Anything else is left alone and reported as skipped, so a future bug in this
//! module cannot kill an unrelated process. A process with no readable argv is
//! skipped: "cannot identify" is never "probably ours".
//!
//! # What boundary a kill owns
//!
//! Chromium is a tree, not a process: renderer, GPU and utility helpers, and a
//! crashpad handler that detaches into a process group of its own. Stopping the
//! root pid alone leaves those children behind, which is the residue this
//! module exists to clear, so every kill here signals the process GROUP of an
//! identified pid (`killpg`) - see [`signal_tree`] and [`owned_group`]. A pid
//! that merely BELONGS to a group led by someone else is the one exception: it
//! is signalled alone, because its group is a boundary this code never
//! identified and `killpg` on it could reach an unrelated process.
//!
//! One pass may need more than one table read: killing the root re-parents the
//! helper that led a group of its own, and that helper only looks like an
//! orphan in the NEXT read. [`sweep_profiles`] loops until nothing names the
//! profile any more, and reclaims the profile directory only then.

use std::path::{Path, PathBuf};
#[cfg(test)]
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

/// The prefix every marker starts with.
pub(crate) const MARKER_PREFIX: &str = "bsh-browser";

/// How long a SIGTERM is waited for before SIGKILL.
///
/// Chromium may not exit promptly on SIGTERM, so use SIGKILL as the final
/// escalation after the graceful wait.
pub(crate) const TERM_GRACE: Duration = Duration::from_secs(2);

/// How long an adopted engine's tree gets before the sweep forces it.
///
/// An orphan is not a window anyone is watching: a second of grace is enough
/// for Chromium to close its own helpers, and a longer wait per leftover would
/// make the first launch after a crash crawl.
const SWEEP_GRACE: Duration = Duration::from_secs(1);

/// How old a profile directory must be before a sweep takes one that no live
/// process names for a leftover.
///
/// A launch in another thread creates the directory before its child reaches
/// exec. That window must never read as "the engine died", or a concurrent
/// launch in this process loses the profile its browser is about to open.
pub(crate) const PROFILE_STALE: Duration = Duration::from_secs(60 * 60);

/// How many kill rounds one sweep may run for a profile.
///
/// One round kills the orphans the table shows. Killing a root's group
/// re-parents the helper that led a group of its own, which only the NEXT read
/// can see as an orphan, so a second round is the normal case; the extra read
/// after them decides whether anything still names the profile and the
/// directory may be reclaimed.
const SWEEP_ROUNDS: usize = 3;

/// One process-table row the profile sweep needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProcessRow {
    /// The process.
    pub(crate) pid: u32,
    /// Its parent, as the OS reports it now.
    pub(crate) ppid: u32,
    /// Its whole command line.
    pub(crate) command: String,
}

/// What a profile sweep did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct SweepReport {
    /// Profile directories whose name is a marker of this build.
    pub(crate) examined: usize,
    /// Orphaned engines whose tree was killed, by root pid.
    pub(crate) killed: Vec<u32>,
    /// Profile directories reclaimed after their engine was gone.
    pub(crate) removed: usize,
    /// Directories left alone and why.
    pub(crate) skipped: Vec<String>,
}

impl SweepReport {
    /// Whether an engine was killed.
    pub(crate) fn killed_any(&self) -> bool {
        !self.killed.is_empty()
    }
}

/// What a pidfile reaping pass did, so a caller can say so instead of guessing.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ReapReport {
    /// Pidfiles that were examined.
    pub(crate) examined: usize,
    /// Pids that were killed, with the marker that identified them.
    pub(crate) reaped: Vec<u32>,
    /// Markers whose recorded leader was already gone: the pidfile was stale,
    /// and it was cleared only once the marker proved no descendant survived
    /// it (a process group outlives its leader).
    pub(crate) cleared: Vec<String>,
    /// Pidfiles left alone and why.
    pub(crate) skipped: Vec<String>,
}

impl ReapReport {
    /// Whether anything was killed.
    pub(crate) fn reaped_any(&self) -> bool {
        !self.reaped.is_empty()
    }
}

/// The OS answers a reaper needs. Injectable, so a test can fake the parent
/// check while still killing a real process.
pub(crate) trait ProcessTable {
    /// The pid's parent.
    fn ppid(&self, pid: u32) -> Option<u32>;
    /// The pid's whole command line.
    fn argv(&self, pid: u32) -> Option<String>;
    /// Whether the pid exists.
    fn alive(&self, pid: u32) -> bool;
    /// Ask the pid's TREE to stop: the whole process group when the pid leads
    /// one, the pid alone when it belongs to a group led by someone else.
    fn terminate(&self, pid: u32) -> bool;
    /// Force the pid's tree to stop, over the same boundary as
    /// [`Self::terminate`].
    fn kill(&self, pid: u32) -> bool;
    /// One read of the whole table: every process whose command line carries
    /// `token`, with its pid, parent and command line.
    ///
    /// `None` means the table could not be read, which is not the same as
    /// "nothing matched": a sweep must never treat a failed read as proof that
    /// a profile has no engine.
    fn matching(&self, token: &str) -> Option<Vec<ProcessRow>>;
    /// Stop the pid AND the tree it owns, confirming the boundary is empty.
    fn kill_tree(&self, pid: u32, grace: Duration) -> bool;
}

/// The real process table, read through the shared cross-platform runtime.
///
/// Inspection uses native process APIs on every host (issue #314): /proc or
/// ps on Unix, the toolhelp snapshot and PEB command-line read on Windows,
/// where the old `ps`/`kill` helpers simply did not exist and the reaper
/// silently skipped every orphan. Only pidfiles this instance's own data
/// directory holds are ever examined, so this is not a process scan, and the
/// marker + orphan identity checks in [`reap_orphans`] are unchanged.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SystemProcesses;

impl ProcessTable for SystemProcesses {
    fn ppid(&self, pid: u32) -> Option<u32> {
        hostkit::proc::process_info(pid)?.ppid
    }

    fn argv(&self, pid: u32) -> Option<String> {
        hostkit::proc::process_info(pid)?.command_line
    }

    fn alive(&self, pid: u32) -> bool {
        hostkit::proc::pid_alive(pid)
    }

    fn terminate(&self, pid: u32) -> bool {
        #[cfg(unix)]
        {
            // SIGTERM to the group, so Chromium's helpers are asked to close
            // too instead of being orphaned by the root's exit.
            signal_tree(pid, libc::SIGTERM)
        }
        #[cfg(not(unix))]
        {
            // Windows has no graceful stop for an arbitrary process; the
            // adopted-pid tree termination is the stop.
            hostkit::proc::TreeOwner::from_pid(pid).kill(std::time::Duration::from_millis(300))
        }
    }

    fn kill(&self, pid: u32) -> bool {
        #[cfg(unix)]
        {
            signal_tree(pid, libc::SIGKILL)
        }
        #[cfg(not(unix))]
        {
            hostkit::proc::TreeOwner::from_pid(pid).kill(std::time::Duration::from_millis(300))
        }
    }

    fn matching(&self, token: &str) -> Option<Vec<ProcessRow>> {
        #[cfg(unix)]
        {
            // One table read for the whole sweep: a per-candidate `ps` would
            // spawn one process per leftover, and a crash can leave many.
            let output = std::process::Command::new("ps")
                .args(["-axo", "pid=,ppid=,command="])
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let text = String::from_utf8_lossy(&output.stdout);
            let mut rows = Vec::new();
            for line in text.lines() {
                let Some(row) = parse_ps_row(line) else {
                    continue;
                };
                if row.command.contains(token) {
                    rows.push(row);
                }
            }
            Some(rows)
        }
        #[cfg(not(unix))]
        {
            // Windows has no portable process enumeration here: the pidfile
            // registry is the recovery path there, and this sweep says "cannot
            // list" instead of guessing which profile has no engine.
            let _ = token;
            None
        }
    }

    fn kill_tree(&self, pid: u32, grace: Duration) -> bool {
        #[cfg(unix)]
        {
            // Only a pid that LEADS its group hands this code a whole
            // boundary, and `killpg` is then exactly the tree kill: renderer,
            // GPU, utility and the crashpad handler all go, and the group is
            // confirmed empty before this returns true.
            if owned_group(pid).is_some() {
                return hostkit::proc::TreeOwner::from_pid(pid).kill(grace);
            }
            // A member's group belongs to a leader this code never identified
            // (signalling that group could reach an unrelated process), so
            // stop the one pid and confirm only IT.
            let _ = signal_tree(pid, libc::SIGTERM);
            if wait_pid_gone(self, pid, Instant::now() + grace) {
                return true;
            }
            // The member outlived the graceful stop. Force it and report the
            // kill as delivered: a pid this process did not parent stays a
            // zombie until its own parent reaps it, and "gone" is not something
            // this confirmation can see. The caller's next table read is what
            // proves nothing still names the profile.
            signal_tree(pid, libc::SIGKILL)
        }
        #[cfg(not(unix))]
        {
            hostkit::proc::TreeOwner::from_pid(pid).kill(grace)
        }
    }
}

/// The process group `pid` LEADS, or `None` when it leads none.
///
/// Chromium's tree can span more than one group - its crashpad handler
/// detaches into a group whose id is its own pid - so a kill must be aimed at
/// the group of the pid it was proved to own. Only a LEADER's group is such a
/// boundary. A pid that merely belongs to a group is a member of a boundary
/// identified somewhere else, possibly this very process's, and `killpg` on it
/// would reach processes no check here ever covered.
#[cfg(unix)]
pub(crate) fn owned_group(pid: u32) -> Option<u32> {
    if pid <= 1 {
        return None;
    }
    // SAFETY: getpgid only reads the pid's group; ESRCH means it is gone.
    let pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
    if pgid <= 1 {
        return None;
    }
    let pgid = pgid as u32;
    if pgid != pid {
        return None;
    }
    // SAFETY: getpgid(0) reads this process's own group, which a group kill
    // must never reach.
    if unsafe { libc::getpgid(0) } as u32 == pgid {
        return None;
    }
    Some(pgid)
}

/// Signal the tree an identified pid owns: its whole process group when it
/// leads one (`killpg`), the single pid otherwise.
///
/// `kill(pid)` stops the root and leaves the helpers Chromium forked behind -
/// a renderer keeps its socket, and the detached crashpad handler keeps its
/// own group - so the group is the smallest honest unit for a kill.
#[cfg(unix)]
pub(crate) fn signal_tree(pid: u32, signal: libc::c_int) -> bool {
    match owned_group(pid) {
        // SAFETY: killpg delivers `signal` to a group this pid was shown to
        // lead, and never to this process's own group.
        Some(group) => unsafe { libc::killpg(group as libc::pid_t, signal) == 0 },
        // SAFETY: a signal to the one pid that was positively identified.
        None => unsafe { libc::kill(pid as libc::pid_t, signal) == 0 },
    }
}

/// Whether the pid is gone by `deadline`, polling the way a kill confirms.
#[cfg(unix)]
fn wait_pid_gone(table: &SystemProcesses, pid: u32, deadline: Instant) -> bool {
    while Instant::now() < deadline {
        if !table.alive(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    !table.alive(pid)
}

/// One `ps -axo pid=,ppid=,command=` row.
///
/// The command line is the TAIL, because it is the only field that may contain
/// spaces: a fixed split would either mangle it or drop it.
#[cfg(unix)]
fn parse_ps_row(line: &str) -> Option<ProcessRow> {
    let line = line.trim_start();
    let pid_end = line.find(char::is_whitespace)?;
    let pid = line.get(..pid_end)?.parse().ok()?;
    let rest = line.get(pid_end..)?.trim_start();
    let ppid_end = rest.find(char::is_whitespace)?;
    let ppid = rest.get(..ppid_end)?.parse().ok()?;
    let command = rest.get(ppid_end..)?.trim_start().to_string();
    Some(ProcessRow { pid, ppid, command })
}

/// What a profile kill did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ProfileKill {
    /// Pids whose tree this pass stopped.
    pub(crate) killed: Vec<u32>,
    /// Processes that still named the profile when the pass gave up.
    pub(crate) left: Vec<u32>,
    /// Whether nothing names the profile any more. False when a process
    /// survived or the table could not be read: "cannot tell" is never clean.
    pub(crate) clean: bool,
}

/// Stop every process that names a profile this caller OWNS.
///
/// A pane's shutdown cannot rely on the root's group alone: Chromium's
/// crashpad handler detaches into a group of its own and outlives a root
/// SIGTERM, which is the residue a closed pane used to leave in `ps`. Naming
/// the profile is proof of ownership here - a per-launch directory under the
/// OS temp directory is named by nothing else - which is why this may kill
/// without the orphan test the crash sweep has to apply. Each holder is
/// signalled through its GROUP ([`ProcessTable::kill_tree`]), and the reads
/// repeat because a killed root re-parents the helper that led another group.
pub(crate) fn kill_profile_holders(
    profile: &Path,
    table: &dyn ProcessTable,
    grace: Duration,
) -> ProfileKill {
    kill_token_holders(&profile.display().to_string(), table, grace)
}

/// Stop every process whose command line names `token`, through its group.
///
/// The profile path is the usual token (it contains the marker), and the
/// MARKER alone is the token the crash reaper uses when the pidfile's leader
/// is already gone: a pid and a process GROUP can both be reused or outlive
/// their leader, but a command line that still names this launch cannot belong
/// to anyone else, so argv is the identity that survives every numeric
/// ambiguity (issue #462).
pub(crate) fn kill_token_holders(
    token: &str,
    table: &dyn ProcessTable,
    grace: Duration,
) -> ProfileKill {
    let mut kill = ProfileKill::default();
    for round in 0..=SWEEP_ROUNDS {
        let Some(rows) = table.matching(MARKER_PREFIX) else {
            // A table that cannot be read is no evidence of a survivor where
            // the ownership boundary is a Job Object (Windows): that job was
            // closed with the root, so the tree is already confirmed gone.
            // On Unix, "cannot read" is never clean.
            kill.clean = cfg!(not(unix));
            break;
        };
        let holders: Vec<u32> = rows
            .iter()
            .filter(|row| row.command.contains(token))
            .map(|row| row.pid)
            .collect();
        if holders.is_empty() {
            kill.clean = true;
            break;
        }
        if round == SWEEP_ROUNDS {
            // Out of rounds: the survivors are reported, not claimed.
            kill.left = holders;
            break;
        }
        let mut stopped = 0usize;
        let mut survived = Vec::new();
        for pid in holders {
            if table.kill_tree(pid, grace) {
                stopped += 1;
                kill.killed.push(pid);
            } else {
                survived.push(pid);
            }
        }
        if stopped == 0 {
            kill.left = survived;
            break;
        }
    }
    kill
}

/// The prefix every marker THIS pid launched starts with.
///
/// The marker's first field is the launcher's pid, and a live pid is unique, so
/// this prefix names this process's own launches and nothing else - not another
/// bsh instance's engines, and not a pid that happens to begin with the same
/// digits (`bsh-browser-12-` never matches a `bsh-browser-123-…` launch).
pub(crate) fn launcher_prefix(pid: u32) -> String {
    format!("{MARKER_PREFIX}-{pid}-")
}

/// The marker a profile directory is named after, when it is one of this
/// build's.
pub(crate) fn marker_of(profile: &Path) -> Option<String> {
    let name = profile.file_name()?.to_str()?;
    marker_parts(name).map(|_| name.to_string())
}

/// What an exit sweep did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ExitReport {
    /// Process trees stopped, by root pid.
    pub(crate) killed: Vec<u32>,
    /// Processes that still named one of this pid's launches when the sweep
    /// gave up.
    pub(crate) left: Vec<u32>,
    /// Profile directories reclaimed once nothing named them.
    pub(crate) removed: usize,
    /// Whether nothing this process launched is still running. False when a
    /// process survived or the table could not be read: "cannot tell" is never
    /// clean.
    pub(crate) clean: bool,
}

/// Stop everything THIS process launched, and reclaim the profiles it left.
///
/// `Drop` reaches this work on the ordinary path, but not every exit runs
/// `Drop`: `std::process::exit`, an unwind out of the window's frame and a pane
/// whose handle a detached thread still holds all reach the process's end with
/// an engine alive. The marker's first field is the launcher's pid, so the
/// prefix is exactly this process's launches - engines, their guardians and any
/// helper that names one of them - and each goes through its own group.
///
/// The profiles go too, and only once the sweep is clean: a directory nobody
/// names any more is the leftover of a launch that is over.
pub(crate) fn stop_launched_engines(table: &dyn ProcessTable, grace: Duration) -> ExitReport {
    stop_launched_engines_of(std::process::id(), table, grace)
}

/// Stop everything a given launcher pid started, and reclaim its profiles.
///
/// Split out from [`stop_launched_engines`] so a test can own a launcher pid
/// that is provably not this process's: the boundary is the whole point of the
/// sweep, and a test that used its own pid would be racing every other test's
/// fake engine.
pub(crate) fn stop_launched_engines_of(
    pid: u32,
    table: &dyn ProcessTable,
    grace: Duration,
) -> ExitReport {
    let prefix = launcher_prefix(pid);
    let kill = kill_token_holders(&prefix, table, grace);
    let mut report = ExitReport {
        killed: kill.killed,
        left: kill.left,
        removed: 0,
        clean: kill.clean,
    };
    if !report.clean {
        // A survivor keeps its profile: it is the evidence the next start
        // needs to identify it by, exactly as a pidfile would be.
        return report;
    }
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return report;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = match path.file_name().and_then(|name| name.to_str()) {
            Some(name) => name,
            None => continue,
        };
        // Prefix first (cheap) and the marker grammar second: a directory that
        // merely starts with this pid's marker text is never removed.
        if !name.starts_with(&prefix) || marker_parts(name).is_none() {
            continue;
        }
        if remove_profile(&path) {
            report.removed += 1;
        }
    }
    report
}

/// Reclaim engines that outlived every record but their own profile.
///
/// A launch writes a pidfile where its CALLER keeps bookkeeping, which is not
/// necessarily a directory any later process scans (the engine tests use a
/// scratch dir per run). The storage directory is the record that survives
/// every caller: it is in the OS temp directory, its name is the marker, and
/// the child's argv names it.
///
/// A profile is a candidate only when its name is a marker of this build. Its
/// engine is killed only when the process table lists a process naming that
/// exact profile as its `--user-data-dir` AND that process is an orphan - a
/// live instance's engine has a live parent and is left alone.
pub(crate) fn sweep_profiles(
    temp_root: &Path,
    stale_after: Duration,
    table: &dyn ProcessTable,
) -> SweepReport {
    let mut report = SweepReport::default();
    let entries = match std::fs::read_dir(temp_root) {
        Ok(entries) => entries,
        Err(_) => return report,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some((launcher, _, _)) = marker_parts(name) else {
            continue;
        };
        report.examined += 1;
        let profile = format!("--user-data-dir={}", path.display());
        // Kill what names this profile, one GENERATION per table read: killing
        // the root's group re-parents the helper that led a group of its own
        // (Chromium's crashpad handler), and only the next read sees it as an
        // orphan. The extra final read decides whether the profile is free.
        let mut killed = 0usize;
        let mut left = 0usize;
        let mut parented = None;
        let mut unreadable = false;
        for round in 0..=SWEEP_ROUNDS {
            let Some(rows) = table.matching(MARKER_PREFIX) else {
                // A table that cannot be read is not evidence that a profile
                // has no engine.
                unreadable = true;
                break;
            };
            let owned: Vec<&ProcessRow> = rows
                .iter()
                .filter(|row| row.command.contains(&profile))
                .collect();
            left = owned.len();
            if owned.is_empty() || round == SWEEP_ROUNDS {
                break;
            }
            let mut orphans = Vec::new();
            parented = None;
            for row in owned {
                if row.ppid == 1 {
                    orphans.push(row.pid);
                } else {
                    parented.get_or_insert(row.ppid);
                }
            }
            if orphans.is_empty() {
                // A live parent still owns the engine: nothing here may touch
                // it, and the profile stays with it.
                break;
            }
            let mut failed = false;
            for pid in orphans {
                if table.kill_tree(pid, SWEEP_GRACE) {
                    killed += 1;
                    report.killed.push(pid);
                } else {
                    failed = true;
                    report
                        .skipped
                        .push(format!("{name}: pid {pid} outlived its tree kill"));
                }
            }
            if failed {
                break;
            }
        }
        if left > 0 || unreadable {
            // An engine this pass could not stop keeps its profile, so the
            // evidence for the next pass is not thrown away.
            match parented {
                Some(parent) => report
                    .skipped
                    .push(format!("{name}: still owned by pid {parent}")),
                None if unreadable => report
                    .skipped
                    .push(format!("{name}: the process table could not be read")),
                None => report
                    .skipped
                    .push(format!("{name}: still names its engine")),
            }
            continue;
        }
        if killed > 0 {
            // The boundary is confirmed empty, but a closing engine can still be
            // flushing its profile: one removal attempt can fail "not empty"
            // and leave megabytes behind for the next pass.
            if remove_profile(&path) {
                report.removed += 1;
            }
            continue;
        }
        // No process names this profile. A launch in another thread creates the
        // directory before its child reaches exec, so a directory whose launcher
        // is still running is not garbage yet. A launcher that is gone can never
        // open this profile: whatever its age, its engine either never started
        // or was reaped above, so the directory goes now. Waiting an hour for
        // the clock leaves a stale profile behind for every crashed launch.
        if !table.alive(launcher) {
            if remove_profile(&path) {
                report.removed += 1;
            }
            continue;
        }
        match age(&path) {
            Some(age) if age >= stale_after => {
                if remove_profile(&path) {
                    report.removed += 1;
                }
            }
            Some(_) => report
                .skipped
                .push(format!("{name}: no engine names it yet")),
            None => report.skipped.push(format!("{name}: age unknown")),
        }
    }
    report
}

/// Remove a reclaimed profile, retrying briefly.
///
/// A terminating engine can still be writing into its profile while the sweep
/// runs, so one `remove_dir_all` fails "not empty". A few bounded retries cover
/// the short flush; a longer one leaves the directory, which the next pass then
/// collects it at once because its launcher is gone.
pub(crate) fn remove_profile(path: &Path) -> bool {
    for _ in 0..5 {
        if let Ok(()) = std::fs::remove_dir_all(path) {
            return true;
        }
        if !path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    !path.exists()
}

/// A marker of this build: `bsh-browser-<pid>-<nanos>-<seq>`.
///
/// Parsed rather than prefix-matched, so a directory a reader happens to name
/// `bsh-browser-notes` is never a candidate.
fn marker_parts(name: &str) -> Option<(u32, u128, u64)> {
    let rest = name.strip_prefix(MARKER_PREFIX)?.strip_prefix('-')?;
    let mut parts = rest.split('-');
    let pid = parts.next()?.parse().ok()?;
    let nanos = parts.next()?.parse().ok()?;
    let seq = parts.next()?.parse().ok()?;
    parts.next().is_none().then_some((pid, nanos, seq))
}

/// How long ago the directory was last written.
fn age(path: &Path) -> Option<Duration> {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()?
        .elapsed()
        .ok()
}

/// A fresh marker no other launch in this process can share.
///
/// The pid is in the name so two bsh instances never collide, and the
/// nanosecond clock covers two launches from one process in one tick (the
/// sequence number is the belt to that brace - the same trap the launch
/// suffix hit).
pub(crate) fn new_marker(seq: u64) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!("{MARKER_PREFIX}-{}-{nanos}-{seq}", std::process::id())
}

/// The directory an instance keeps its engine pidfiles in.
pub(crate) fn pid_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("engines")
}

/// Write the pidfile for a child, atomically enough for a reader.
pub(crate) fn write_pidfile(state_dir: &Path, pid: u32, marker: &str) -> std::io::Result<PathBuf> {
    let dir = pid_dir(state_dir);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{marker}.pid"));
    let body = format!("{pid}\n{marker}\n");
    // Write beside it and rename, so a reader never sees half a line.
    let scratch = dir.join(format!("{marker}.pid.tmp"));
    std::fs::write(&scratch, body)?;
    std::fs::rename(&scratch, &path)?;
    Ok(path)
}

/// Reap every orphaned engine this data directory knows about.
pub(crate) fn reap_orphans(state_dir: &Path, table: &dyn ProcessTable) -> ReapReport {
    let dir = pid_dir(state_dir);
    let mut report = ReapReport::default();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(_) => return report,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("pid") {
            continue;
        }
        report.examined += 1;
        let Some(file_marker) = path.file_stem().and_then(|stem| stem.to_str()) else {
            report
                .skipped
                .push(format!("{}: no marker in the name", path.display()));
            continue;
        };
        let file_marker = file_marker.to_string();
        if !file_marker.starts_with(MARKER_PREFIX) {
            report
                .skipped
                .push(format!("{file_marker}: not a bsh marker"));
            continue;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => {
                report
                    .skipped
                    .push(format!("{file_marker}: unreadable ({error})"));
                continue;
            }
        };
        let mut lines = text.lines();
        let pid = lines
            .next()
            .and_then(|line| line.trim().parse::<u32>().ok());
        let recorded = lines.next().map(str::trim).unwrap_or_default();
        let Some(pid) = pid.filter(|pid| *pid > 1) else {
            report.skipped.push(format!("{file_marker}: no usable pid"));
            continue;
        };
        if recorded != file_marker {
            report.skipped.push(format!(
                "{file_marker}: the pidfile names a different marker ({recorded})"
            ));
            continue;
        }
        if !table.alive(pid) {
            // The LEADER is gone, not necessarily its tree (issue #462): on
            // Unix a process group and its members outlive their leader, so
            // Chromium's helpers can still be running while the recorded pid
            // names nobody. The pidfile's marker travels in every one of this
            // launch's command lines, so the descendants are identified by
            // ARGV - never by re-signalling a pid or a pgid the kernel may have
            // handed to an unrelated process since.
            let leftovers = kill_token_holders(&file_marker, table, TERM_GRACE);
            if !leftovers.clean {
                // A survivor keeps the record: it is how the next pass finds
                // the process this one could not stop.
                let detail = if leftovers.left.is_empty() {
                    String::from("the process table could not be read")
                } else {
                    format!("process(es) {:?} still name it", leftovers.left)
                };
                report.skipped.push(format!(
                    "{file_marker}: its leader {pid} is gone but {detail}"
                ));
                continue;
            }
            let _ = std::fs::remove_file(&path);
            report.cleared.push(file_marker);
            continue;
        }
        match table.ppid(pid) {
            Some(1) => {}
            Some(parent) => {
                report.skipped.push(format!(
                    "{file_marker}: pid {pid} is not an orphan (parent {parent})"
                ));
                continue;
            }
            None => {
                report
                    .skipped
                    .push(format!("{file_marker}: pid {pid} has no readable parent"));
                continue;
            }
        }
        match table.argv(pid) {
            Some(argv) if argv.contains(&file_marker) => {}
            Some(_) => {
                report.skipped.push(format!(
                    "{file_marker}: pid {pid} does not carry the marker in its argv"
                ));
                continue;
            }
            None => {
                report
                    .skipped
                    .push(format!("{file_marker}: pid {pid} has no readable argv"));
                continue;
            }
        }
        // The GROUP, not just the pid: Chromium's helpers outlive a root
        // SIGKILL, and the group is the boundary the launcher established. The
        // kill reports whether that boundary really emptied, so a survivor is
        // reported instead of being forgotten.
        if !table.kill_tree(pid, TERM_GRACE) {
            report
                .skipped
                .push(format!("{file_marker}: pid {pid} outlived its tree kill"));
            continue;
        }
        let _ = std::fs::remove_file(&path);
        report.reaped.push(pid);
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// A table that answers `ppid` from a map and everything else from the real
    /// OS, so a test can make a REAL child look orphaned without reparenting it.
    struct FakeParents {
        parents: HashMap<u32, Option<u32>>,
        /// Parent answers for a scripted sequence of table reads, when a test
        /// models what a kill changes about the NEXT read. The first read takes
        /// the first map, and the last map repeats.
        reads: Mutex<Vec<HashMap<u32, Option<u32>>>>,
        real: SystemProcesses,
        killed: Mutex<Vec<u32>>,
    }

    impl FakeParents {
        fn new(parents: HashMap<u32, Option<u32>>) -> Self {
            Self {
                parents,
                reads: Mutex::new(Vec::new()),
                real: SystemProcesses,
                killed: Mutex::new(Vec::new()),
            }
        }

        /// A table whose parent answers change between reads.
        fn with_reads(reads: Vec<HashMap<u32, Option<u32>>>) -> Self {
            Self {
                parents: HashMap::new(),
                reads: Mutex::new(reads),
                real: SystemProcesses,
                killed: Mutex::new(Vec::new()),
            }
        }

        /// The answers this read serves: the next scripted map, or the one
        /// static map every read shares.
        fn answers(&self) -> HashMap<u32, Option<u32>> {
            let mut reads = match self.reads.lock() {
                Ok(reads) => reads,
                Err(_) => return HashMap::new(),
            };
            if reads.len() > 1 {
                reads.remove(0)
            } else {
                reads
                    .first()
                    .cloned()
                    .unwrap_or_else(|| self.parents.clone())
            }
        }
    }

    impl ProcessTable for FakeParents {
        fn ppid(&self, pid: u32) -> Option<u32> {
            self.parents.get(&pid).copied().flatten()
        }

        fn argv(&self, pid: u32) -> Option<String> {
            self.real.argv(pid)
        }

        fn alive(&self, pid: u32) -> bool {
            self.real.alive(pid)
        }

        fn terminate(&self, pid: u32) -> bool {
            self.killed.lock().map(|mut list| list.push(pid)).ok();
            self.real.terminate(pid)
        }

        fn kill(&self, pid: u32) -> bool {
            self.real.kill(pid)
        }

        /// Only the pids this test put in the map: a real table read would list
        /// every leftover engine on the machine, and a unit test must not act on
        /// processes it did not start. A pid this fake already killed is not in
        /// the next read either - the kernel may still list it as a zombie of
        /// this test until it is reaped, and a zombie is not a live engine.
        fn matching(&self, token: &str) -> Option<Vec<ProcessRow>> {
            let answers = self.answers();
            let killed = self.killed.lock().map(|list| list.clone()).ok()?;
            let rows = self.real.matching(token)?;
            Some(
                rows.into_iter()
                    .filter(|row| answers.contains_key(&row.pid) && !killed.contains(&row.pid))
                    .map(|row| ProcessRow {
                        ppid: answers[&row.pid].unwrap_or(row.ppid),
                        ..row
                    })
                    .collect(),
            )
        }

        /// The sleepers are spawned without a boundary of their own, so the
        /// production kill signals this pid alone (see `owned_group`); the
        /// real implementation decides that, so the fake does not have to.
        fn kill_tree(&self, pid: u32, grace: Duration) -> bool {
            self.killed.lock().map(|mut list| list.push(pid)).ok();
            self.real.kill_tree(pid, grace)
        }
    }

    /// A table whose kills never confirm anything: the case a reaper must
    /// report instead of claiming as reaped (issue #462).
    struct Unkillable(FakeParents);

    impl ProcessTable for Unkillable {
        fn ppid(&self, pid: u32) -> Option<u32> {
            self.0.ppid(pid)
        }

        fn argv(&self, pid: u32) -> Option<String> {
            self.0.argv(pid)
        }

        fn alive(&self, pid: u32) -> bool {
            self.0.alive(pid)
        }

        fn terminate(&self, _pid: u32) -> bool {
            false
        }

        fn kill(&self, _pid: u32) -> bool {
            false
        }

        fn matching(&self, token: &str) -> Option<Vec<ProcessRow>> {
            self.0.matching(token)
        }

        fn kill_tree(&self, _pid: u32, _grace: Duration) -> bool {
            false
        }
    }

    fn scratch(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("bsh-reap-test-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    }

    /// A real process whose argv carries `marker` when `marked` is true.
    fn spawn_sleeper(marker: &str, marked: bool) -> std::process::Child {
        let mut command = Command::new("/bin/sh");
        // A LOOP, not a single command: `sh -c "sleep 30"` execs sleep and the
        // extra argv word vanishes with the shell, which made this test look
        // like the reaper refusing a marked child. The loop keeps the shell
        // alive with its whole argv intact.
        command.arg("-c").arg("while :; do sleep 1; done");
        if marked {
            command.arg(marker);
        } else {
            command.arg("unrelated-token");
        }
        command.spawn().expect("a sleeper")
    }

    /// Block until the OS exposes `token` in the pid's argv.
    ///
    /// `Command::spawn` returns before the child's exec is always observable:
    /// for a moment `/proc/<pid>/cmdline` is empty, and `process_info`
    /// correctly reports that as unreadable instead of guessing. Production
    /// never races here (the orphan was spawned by an earlier process), so the
    /// wait belongs in the test - without it this test measures the spawn
    /// window, not the reaper.
    fn wait_for_argv(pid: u32, token: &str) {
        let table = SystemProcesses;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if table.argv(pid).is_some_and(|argv| argv.contains(token)) {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("pid {pid} never reported {token} in its argv");
    }

    /// A real process naming `profile` as its `--user-data-dir`, the way the
    /// engine does.
    fn spawn_profile_engine(profile: &Path) -> std::process::Child {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("while :; do sleep 1; done")
            .arg("sh")
            .arg(format!("--user-data-dir={}", profile.display()));
        command.spawn().expect("a marked sleeper")
    }

    /// Block until the child is really gone, so a failed kill is reported as
    /// one instead of as a passing test.
    fn wait_for_exit(child: &mut std::process::Child) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if child.try_wait().expect("wait").is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("the child did not exit");
    }

    #[test]
    fn the_reaper_kills_exactly_the_marker_carrying_orphan() {
        let dir = scratch("kill");
        let owned = new_marker(1);
        let foreign = new_marker(2);
        let mut marked = spawn_sleeper(&owned, true);
        let mut unmarked = spawn_sleeper(&foreign, false);
        let marked_pid = marked.id();
        let unmarked_pid = unmarked.id();
        wait_for_argv(marked_pid, &owned);
        wait_for_argv(unmarked_pid, "unrelated-token");

        // Both look orphaned to the fake table; only one carries the marker in
        // its REAL argv, which is the identification that matters.
        let table = FakeParents::new(HashMap::from([
            (marked_pid, Some(1)),
            (unmarked_pid, Some(1)),
        ]));
        write_pidfile(&dir, marked_pid, &owned).expect("a pidfile");
        write_pidfile(&dir, unmarked_pid, &foreign).expect("a pidfile");

        let report = reap_orphans(&dir, &table);
        assert_eq!(report.examined, 2, "{report:?}");
        assert_eq!(report.reaped, vec![marked_pid], "{report:?}");
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        assert!(
            report.skipped[0].contains("does not carry the marker"),
            "{report:?}"
        );
        // The marked child is really dead; the unrelated one still runs.
        let deadline = Instant::now() + Duration::from_secs(5);
        while marked.try_wait().expect("wait").is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            marked.try_wait().expect("wait").is_some(),
            "the marker-carrying orphan must be dead"
        );
        let _ = unmarked.kill();
        let _ = unmarked.wait();

        // The unmarked child's pidfile was deliberately NOT removed by the
        // first pass (it was never identified as ours). Once its process is
        // gone, the next pass sees a stale pidfile and clears it; the pass after
        // that has nothing to examine, so nothing can be killed twice.
        let stale = reap_orphans(&dir, &table);
        assert!(stale.reaped.is_empty(), "{stale:?}");
        assert_eq!(stale.examined, 1, "{stale:?}");
        let again = reap_orphans(&dir, &table);
        assert_eq!(again.examined, 0, "{again:?}");
    }

    #[test]
    fn a_live_child_of_a_live_parent_is_never_killed() {
        let dir = scratch("parented");
        let marker = new_marker(3);
        let mut child = spawn_sleeper(&marker, true);
        let pid = child.id();
        let table = FakeParents::new(HashMap::from([(pid, Some(std::process::id()))]));
        write_pidfile(&dir, pid, &marker).expect("a pidfile");
        let report = reap_orphans(&dir, &table);
        assert!(report.reaped.is_empty(), "{report:?}");
        assert!(
            report
                .skipped
                .iter()
                .any(|line| line.contains("not an orphan")),
            "{report:?}"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn a_pidfile_whose_marker_does_not_match_is_not_an_identity() {
        let dir = scratch("mismatch");
        let marker = new_marker(4);
        let mut child = spawn_sleeper(&marker, true);
        let pid = child.id();
        // The file NAME is a bsh marker but its body names another one, so the
        // pidfile cannot be used to kill this pid.
        let path = pid_dir(&dir).join(format!("{marker}.pid"));
        std::fs::create_dir_all(pid_dir(&dir)).expect("a directory");
        std::fs::write(&path, format!("{pid}\nbsh-browser-someone-else\n")).expect("a pidfile");
        let table = FakeParents::new(HashMap::from([(pid, Some(1))]));
        let report = reap_orphans(&dir, &table);
        assert!(report.reaped.is_empty(), "{report:?}");
        assert!(
            report
                .skipped
                .iter()
                .any(|line| line.contains("different marker")),
            "{report:?}"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    /// The record that survives a launcher: the profile directory itself.
    ///
    /// This is the case a pidfile cannot cover - a scratch state directory is
    /// never scanned again, so the child of a killed launcher used to stay
    /// alive forever. The sweep finds it by the marker in the directory's name
    /// and the child's argv, and reclaims the directory.
    #[test]
    fn a_leftover_profile_gives_its_orphaned_engine_up() {
        let root = scratch("sweep");
        let marker = new_marker(6);
        let profile = root.join(&marker);
        std::fs::create_dir_all(&profile).expect("a profile");
        let mut child = spawn_profile_engine(&profile);
        let pid = child.id();
        wait_for_argv(pid, &format!("--user-data-dir={}", profile.display()));

        // Only this child's row is visible to the fake table, and it looks
        // orphaned: the launcher that owns it is gone.
        let table = FakeParents::new(HashMap::from([(pid, Some(1))]));
        let report = sweep_profiles(&root, PROFILE_STALE, &table);
        assert_eq!(report.examined, 1, "{report:?}");
        assert_eq!(report.killed, vec![pid], "{report:?}");
        assert_eq!(report.removed, 1, "{report:?}");
        assert!(!profile.exists(), "the profile directory is reclaimed");
        wait_for_exit(&mut child);
        // A second pass has nothing left to find.
        let again = sweep_profiles(&root, PROFILE_STALE, &table);
        assert_eq!(again.examined, 0, "{again:?}");
    }

    #[test]
    fn a_profile_owned_by_a_live_parent_is_left_alone() {
        let root = scratch("sweep-parented");
        let marker = new_marker(7);
        let profile = root.join(&marker);
        std::fs::create_dir_all(&profile).expect("a profile");
        let mut child = spawn_profile_engine(&profile);
        let pid = child.id();
        wait_for_argv(pid, &format!("--user-data-dir={}", profile.display()));
        let table = FakeParents::new(HashMap::from([(pid, Some(std::process::id()))]));
        let report = sweep_profiles(&root, PROFILE_STALE, &table);
        assert!(report.killed.is_empty(), "{report:?}");
        assert_eq!(report.removed, 0, "{report:?}");
        assert!(
            report
                .skipped
                .iter()
                .any(|line| line.contains("still owned")),
            "{report:?}"
        );
        assert!(profile.exists(), "a live engine keeps its profile");
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// No process names the profile: a launch that died before the child
    /// started, or one whose engine already exited. A FRESH directory may be a
    /// launch in flight in another thread, so only an old one is reclaimed.
    #[test]
    fn a_profile_with_no_engine_is_reclaimed_only_when_it_is_old() {
        let root = scratch("sweep-stale");
        let marker = new_marker(8);
        let profile = root.join(&marker);
        std::fs::create_dir_all(&profile).expect("a profile");
        let table = FakeParents::new(HashMap::new());

        // The production threshold: a directory this young could belong to a
        // launch whose child has not reached exec yet.
        let young = sweep_profiles(&root, PROFILE_STALE, &table);
        assert_eq!(young.removed, 0, "{young:?}");
        assert!(profile.exists(), "a fresh profile is not garbage");
        assert!(
            young
                .skipped
                .iter()
                .any(|line| line.contains("no engine names it yet")),
            "{young:?}"
        );

        // With no age to wait out, the same empty profile is reclaimed.
        let old = sweep_profiles(&root, Duration::ZERO, &table);
        assert_eq!(old.removed, 1, "{old:?}");
        assert!(!profile.exists(), "an old empty profile is reclaimed");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The marker names the launcher, so a dead launcher is proof the profile
    /// can never be opened - not something an age threshold has to wait out.
    #[test]
    fn a_profile_whose_launcher_is_gone_is_reclaimed_at_once() {
        let root = scratch("sweep-launcher");
        let mut gone = spawn_sleeper("launcher", false);
        let dead_pid = gone.id();
        let _ = gone.kill();
        let _ = gone.wait();
        let marker = new_marker(9);
        let dead_marker = marker.replacen(
            &format!("-{}-", std::process::id()),
            &format!("-{dead_pid}-"),
            1,
        );
        assert!(
            marker_parts(&dead_marker).is_some_and(|(pid, _, _)| pid == dead_pid),
            "{dead_marker}"
        );
        let profile = root.join(&dead_marker);
        std::fs::create_dir_all(&profile).expect("a profile");
        let table = FakeParents::new(HashMap::new());

        let report = sweep_profiles(&root, PROFILE_STALE, &table);
        assert_eq!(report.examined, 1, "{report:?}");
        assert_eq!(report.removed, 1, "{report:?}");
        assert!(
            !profile.exists(),
            "a fresh profile whose launcher is gone is garbage"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_directory_that_only_resembles_a_marker_is_never_examined() {
        let root = scratch("sweep-names");
        for name in [
            "bsh-browser-notes",
            "bsh-browser-12-34",
            "bsh-browser-12-34-56-78",
            "chrome-profile",
        ] {
            std::fs::create_dir_all(root.join(name)).expect("a directory");
        }
        let table = FakeParents::new(HashMap::new());
        let report = sweep_profiles(&root, Duration::ZERO, &table);
        assert_eq!(report.examined, 0, "{report:?}");
        assert_eq!(report.removed, 0, "{report:?}");
        for name in ["bsh-browser-notes", "chrome-profile"] {
            assert!(root.join(name).exists(), "{name} must be left alone");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A root that leads its own group takes its WHOLE tree with it.
    ///
    /// The background `sleep` is a child of the root and in its group: a
    /// root-only kill leaves it running, which is exactly the residue a
    /// Browser pane must not produce on a machine.
    #[cfg(unix)]
    #[test]
    fn the_tree_kill_reaches_a_grandchild_in_the_same_group() {
        use std::os::unix::process::CommandExt;

        let dir = scratch("killpg-tree");
        let marker = new_marker(10);
        let pidfile = dir.join("grandchild.pid");
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(format!(
                "sleep 30 & echo $! > {}; while :; do sleep 1; done",
                pidfile.display()
            ))
            .arg("sh")
            .arg(format!("--user-data-dir={}", dir.join(&marker).display()));
        command.process_group(0);
        let mut child = command.spawn().expect("an engine-shaped tree");
        let root_pid = child.id();
        assert_eq!(
            owned_group(root_pid),
            Some(root_pid),
            "a root spawned with its own group must be classified as its leader"
        );
        let grandchild = wait_for_pidfile(&pidfile);
        assert_eq!(
            owned_group(grandchild),
            None,
            "a group member is not a boundary of its own"
        );
        assert!(
            SystemProcesses.kill_tree(root_pid, Duration::from_millis(500)),
            "the tree kill must confirm an empty group"
        );
        wait_for_exit(&mut child);
        assert!(
            !SystemProcesses.alive(grandchild),
            "pid {grandchild} is in the root's group and must die with it"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A child with no boundary of its own is signalled ALONE: its group is
    /// this test's, and `killpg` on it would take the harness down.
    #[cfg(unix)]
    #[test]
    fn a_pid_that_leads_no_group_is_never_signalled_as_one() {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg("while :; do sleep 1; done");
        let mut child = command.spawn().expect("a plain child");
        let pid = child.id();
        assert_eq!(owned_group(pid), None, "a plain child leads no group");
        assert!(
            signal_tree(pid, libc::SIGTERM),
            "the single pid is still signalled"
        );
        wait_for_exit(&mut child);
    }

    /// Chromium's tree spans more than one group: its crashpad handler
    /// detaches into a group of its own, so a root's group kill cannot reach it.
    /// The sweep must read the table AGAIN after that kill - the helper is an
    /// orphan only then - and it must not reclaim the profile while anything
    /// still names it.
    #[cfg(unix)]
    #[test]
    fn a_detached_helper_is_taken_in_the_read_after_the_root_dies() {
        let root = scratch("sweep-detached");
        let marker = new_marker(11);
        let profile = root.join(&marker);
        std::fs::create_dir_all(&profile).expect("a profile");
        let mut engine = spawn_profile_engine(&profile);
        let mut helper = spawn_profile_engine(&profile);
        let engine_pid = engine.id();
        let helper_pid = helper.id();
        let marker_arg = format!("--user-data-dir={}", profile.display());
        wait_for_argv(engine_pid, &marker_arg);
        wait_for_argv(helper_pid, &marker_arg);

        // The first read is the crash: the root is an orphan, its detached
        // helper is still parented by it. The second read is after the root's
        // kill, when the OS has re-parented the helper and it is an orphan too.
        let table = FakeParents::with_reads(vec![
            HashMap::from([(engine_pid, Some(1)), (helper_pid, Some(engine_pid))]),
            HashMap::from([(engine_pid, Some(1)), (helper_pid, Some(1))]),
        ]);
        let report = sweep_profiles(&root, PROFILE_STALE, &table);
        assert_eq!(report.examined, 1, "{report:?}");
        assert_eq!(
            report.killed,
            vec![engine_pid, helper_pid],
            "both generations are killed: {report:?}"
        );
        assert_eq!(
            report.removed, 1,
            "the profile goes only once nothing names it: {report:?}"
        );
        assert!(!profile.exists(), "the profile directory is reclaimed");
        wait_for_exit(&mut engine);
        wait_for_exit(&mut helper);
        let again = sweep_profiles(&root, PROFILE_STALE, &table);
        assert_eq!(again.examined, 0, "{again:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The pidfile path kills the GROUP too, not just the recorded pid.
    ///
    /// The record identifies the root, and the root's group is what actually
    /// has to go: the helper in that group used to outlive a root-only kill.
    #[cfg(unix)]
    #[test]
    fn the_pidfile_reap_kills_the_engines_whole_group() {
        use std::os::unix::process::CommandExt;

        let dir = scratch("reap-group");
        let marker = new_marker(12);
        let pidfile = dir.join("grandchild.pid");
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(format!(
                "sleep 30 & echo $! > {}; while :; do sleep 1; done",
                pidfile.display()
            ))
            .arg(marker.clone());
        command.process_group(0);
        let mut child = command.spawn().expect("an engine-shaped tree");
        let root_pid = child.id();
        wait_for_argv(root_pid, &marker);
        let grandchild = wait_for_pidfile(&pidfile);

        let table = FakeParents::new(HashMap::from([(root_pid, Some(1))]));
        write_pidfile(&dir, root_pid, &marker).expect("a pidfile");
        let report = reap_orphans(&dir, &table);
        assert_eq!(report.reaped, vec![root_pid], "{report:?}");
        wait_for_exit(&mut child);
        assert!(
            !SystemProcesses.alive(grandchild),
            "pid {grandchild} is in the reaped group and must die with it"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A pane's shutdown sweeps by PROFILE, so the group Chromium's crashpad
    /// handler detaches into cannot outlive it.
    ///
    /// The root below leads its own group with a child in it; the "crashpad"
    /// helper leads a group of ITS own, which no root kill can reach. Both name
    /// the profile, which is what makes them this launch's and nothing else's.
    #[cfg(unix)]
    #[test]
    fn a_profile_kill_takes_the_detached_group_and_reports_clean() {
        use std::os::unix::process::CommandExt;

        let dir = scratch("kill-profile");
        let marker = new_marker(13);
        let profile = dir.join(&marker);
        std::fs::create_dir_all(&profile).expect("a profile");
        let child_pidfile = dir.join("child.pid");
        let mut root_command = Command::new("/bin/sh");
        root_command
            .arg("-c")
            .arg(format!(
                "sleep 30 & echo $! > {}; while :; do sleep 1; done",
                child_pidfile.display()
            ))
            .arg("sh")
            .arg(format!("--user-data-dir={}", profile.display()));
        root_command.process_group(0);
        let mut root = root_command.spawn().expect("a root");
        let root_pid = root.id();
        let mut detached_command = Command::new("/bin/sh");
        detached_command
            .arg("-c")
            .arg("while :; do sleep 1; done")
            .arg("sh")
            .arg(format!("--database={}/Crashpad", profile.display()));
        detached_command.process_group(0);
        let mut detached = detached_command.spawn().expect("a detached helper");
        let detached_pid = detached.id();
        wait_for_argv(root_pid, &format!("--user-data-dir={}", profile.display()));
        wait_for_argv(detached_pid, "Crashpad");
        let group_child = wait_for_pidfile(&child_pidfile);

        let kill = kill_profile_holders(&profile, &SystemProcesses, Duration::from_millis(500));
        assert!(kill.clean, "nothing may name the profile: {kill:?}");
        assert_eq!(kill.killed.len(), 2, "{kill:?}");
        assert!(kill.killed.contains(&root_pid), "{kill:?}");
        assert!(kill.killed.contains(&detached_pid), "{kill:?}");
        wait_for_exit(&mut root);
        wait_for_exit(&mut detached);
        assert!(
            !SystemProcesses.alive(group_child),
            "the root's group child dies with the group kill"
        );
        assert!(
            profile.exists(),
            "the profile is the caller's to remove, never the kill's"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A survivor keeps the pidfile and is reported, never claimed as a reap
    /// (issue #462).
    ///
    /// `reap_orphans` used to remove the record and count the pid as reaped
    /// without checking what the kill established. A pidfile that outlives a
    /// failure is what lets the NEXT pass try again; a record deleted under a
    /// living process is a leak nobody can find.
    #[test]
    fn a_surviving_engine_keeps_its_pidfile_and_is_not_reported_as_reaped() {
        let dir = scratch("survivor");
        let marker = new_marker(14);
        let mut child = spawn_sleeper(&marker, true);
        let pid = child.id();
        wait_for_argv(pid, &marker);
        let table = Unkillable(FakeParents::new(HashMap::from([(pid, Some(1))])));
        write_pidfile(&dir, pid, &marker).expect("a pidfile");

        let report = reap_orphans(&dir, &table);
        assert!(
            report.reaped.is_empty(),
            "an unconfirmed kill is never a reap: {report:?}"
        );
        assert!(report.cleared.is_empty(), "{report:?}");
        assert!(
            report
                .skipped
                .iter()
                .any(|line| line.contains("outlived its tree kill")),
            "{report:?}"
        );
        assert!(
            pid_dir(&dir).join(format!("{marker}.pid")).exists(),
            "the record must stay for the next pass: {report:?}"
        );
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A leader that exits does not take its group's record with it (issue #462).
    ///
    /// A process GROUP outlives its leader on Unix, so `alive(pid)` false used
    /// to mean the pidfile was simply deleted - while the engine's helpers were
    /// still running. The record's MARKER travels in every one of the launch's
    /// command lines, so the pass finds them by argv, never by re-signalling a
    /// pid or pgid the kernel may have handed to someone else.
    #[cfg(unix)]
    #[test]
    fn a_group_that_outlives_its_leader_is_still_reaped() {
        use std::os::unix::process::CommandExt;

        let dir = scratch("reap-leader-gone");
        let marker = new_marker(15);
        let member_pidfile = dir.join("member.pid");
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(format!(
                "/bin/sh -c 'while :; do sleep 1; done' {marker} & echo $! > {}; exit 0",
                member_pidfile.display()
            ))
            .arg(marker.clone());
        command.process_group(0);
        let mut leader = command.spawn().expect("a leader");
        let leader_pid = leader.id();
        // The leader writes its member's pid and exits at once, so by the first
        // poll its /proc entry is a zombie that reports no argv. What the test
        // needs from the leader is the group it led, not its command line: the
        // member carries the marker, and the leader only has to be gone.
        let member = wait_for_pidfile(&member_pidfile);
        wait_for_argv(member, &marker);
        // The LEADER exits and is reaped; its group and its member do not.
        wait_for_exit(&mut leader);
        assert!(!SystemProcesses.alive(leader_pid), "the leader is gone");
        assert!(SystemProcesses.alive(member), "the member is still running");
        write_pidfile(&dir, leader_pid, &marker).expect("a pidfile");

        let report = reap_orphans(&dir, &SystemProcesses);
        assert!(report.reaped.is_empty(), "{report:?}");
        assert_eq!(
            report.cleared,
            vec![marker.clone()],
            "the stale record is cleared only after the marker is clean: {report:?}"
        );
        assert!(
            !SystemProcesses.alive(member),
            "the surviving member {member} is killed by its marker"
        );
        assert!(
            !pid_dir(&dir).join(format!("{marker}.pid")).exists(),
            "nothing names the marker any more, so the record goes"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The exit sweep stops this launcher's launches and nothing else.
    ///
    /// The marker's first field is the launcher's pid, which is what makes one
    /// bsh instance's exit safe: its own engines and their profiles go, a
    /// neighbour whose pid merely starts with the same digits keeps everything.
    #[cfg(unix)]
    #[test]
    fn the_exit_sweep_stops_only_its_own_launch_and_reclaims_its_profile() {
        let launcher = 424_242;
        let marker = format!("bsh-browser-{launcher}-1000-1");
        let profile = std::env::temp_dir().join(&marker);
        std::fs::create_dir_all(&profile).expect("a profile");
        let mut engine = spawn_profile_engine(&profile);
        let engine_pid = engine.id();
        wait_for_argv(
            engine_pid,
            &format!("--user-data-dir={}", profile.display()),
        );

        let neighbour_marker = format!("bsh-browser-{launcher}9-1000-1");
        let neighbour_profile = std::env::temp_dir().join(&neighbour_marker);
        std::fs::create_dir_all(&neighbour_profile).expect("a neighbour's profile");
        let mut neighbour = spawn_profile_engine(&neighbour_profile);
        let neighbour_pid = neighbour.id();
        wait_for_argv(
            neighbour_pid,
            &format!("--user-data-dir={}", neighbour_profile.display()),
        );

        let report =
            stop_launched_engines_of(launcher, &SystemProcesses, Duration::from_millis(200));
        assert!(report.clean, "{report:?}");
        assert_eq!(
            report.killed,
            vec![engine_pid],
            "only this launcher's engine is stopped: {report:?}"
        );
        assert_eq!(report.removed, 1, "its profile is reclaimed: {report:?}");
        wait_for_exit(&mut engine);
        assert!(!profile.exists(), "the launch's profile is reclaimed");
        assert!(
            SystemProcesses.alive(neighbour_pid),
            "a neighbouring pid's engine is never signalled"
        );
        assert!(
            neighbour_profile.exists(),
            "a neighbouring pid's profile is never removed"
        );
        let _ = neighbour.kill();
        let _ = neighbour.wait();
        let _ = std::fs::remove_dir_all(&neighbour_profile);
    }

    /// A pid a test process wrote down, once that pid is observable.
    #[cfg(unix)]
    fn wait_for_pidfile(path: &Path) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(pid) = std::fs::read_to_string(path)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok())
            {
                return pid;
            }
            assert!(
                Instant::now() < deadline,
                "{} never reported a pid",
                path.display()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}
