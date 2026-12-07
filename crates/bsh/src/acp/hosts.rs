//! The Host that serves a workspace this connection was not started in.
//!
//! An ACP client is started per folder, and so is the Host: `bsh acp` resolves
//! the folder it was launched in, and the Host it talks to serves that folder
//! and no other ([`crate::runtime::embed`] starts one, or the launch attaches to
//! the one already running for it). A session, however, belongs to the folder
//! that created it - its document lives in that folder's `.bsh/sessions`, its
//! store is that folder's - so the editor's *current* folder is the wrong place
//! to look for a session the reader left behind when they switched projects.
//!
//! This module is the answer to that mismatch: a session names a folder, and a
//! folder's Host is reached on demand, whichever folder the process happens to
//! serve. The scenario it exists for, end to end:
//!
//! 1. the editor opens folder `a` and creates session `s`; `bsh acp` for `a`
//!    starts the Host for `a`, which writes `s` into `a/.bsh/sessions`;
//! 2. the editor is closed and opened again in folder `b`; ACP asks the `b`
//!    connection to `session/load` `s` - the session the editor had open;
//! 3. `b`'s Host has never heard of `s`. The load is answered by `a`'s Host
//!    instead: it is started (or attached to) for `a` on the way, and this
//!    connection's frames and commands for `s` go there from then on.
//!
//! One connection therefore speaks for several Hosts, and which one a frame or
//! a command belongs to is decided by the session id - the Host is looked up per
//! session, never per connection. Everything else stays as it was: the folder
//! the process serves is still the one `session/new` creates in and the one an
//! ACP `cwd` is checked against.
//!
//! **Which folders are searched.** A Host's own durable records name them: the
//! workspace data directories under the machine's data root carry the root they
//! serve ([`crate::runtime::workspace_record`]), and the window's settings
//! registry names the folders it registered. A folder in neither has never been
//! served on this machine, so no session of it can exist.
//!
//! **Cost.** A session of the folder this process serves - the ordinary case -
//! never reaches this module: [`Server`](super::server::Server) keeps its own
//! connection for those and calls [`Workspaces::home`] only when that folder
//! does not hold the session. Nothing is started for a load that turns out to
//! be unknown everywhere.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;

use crate::runtime::client::RuntimeClient;
use crate::runtime::contract::ServerFrame;
use crate::runtime::embed::Authority;
use crate::runtime::ids::SessionId;

/// A Host reached for one session's own folder.
pub(crate) struct Home {
    /// The folder that Host serves, canonical.
    pub(crate) root: PathBuf,
    /// The connection to it, which serves every session of that folder.
    pub(crate) client: RuntimeClient,
    /// Its frame stream - `None` when this connection already forwards one for
    /// that Host, so the frames arrive once instead of twice.
    pub(crate) frames: Option<Receiver<ServerFrame>>,
}

/// The way a connection reaches the folders it was not started in.
///
/// A trait rather than a concrete type so the adapter can be handed something
/// that answers "no folder serves this session" - which is exactly what a
/// connection started for the folder it serves needs most of the time, and what
/// every test in [`super::server`] gets.
pub(crate) trait Workspaces {
    /// The Host that serves `session`'s folder, opened or attached on the way.
    ///
    /// `Ok(None)` means no folder known to this machine holds the session;
    /// `Err` means one does and its Host could not be reached, and the message
    /// says why.
    fn home(&mut self, session: SessionId) -> Result<Option<Home>, String>;
}

/// The answer for a connection that serves one folder and nothing else.
///
/// A session outside that folder is unknown to it, which is the behaviour
/// before this module existed and still the right one when the caller has no
/// business opening a second Host - the adapter's own tests, which have one
/// folder and one Host and no launch behind them.
#[cfg(test)]
pub(crate) struct Local;

#[cfg(test)]
impl Workspaces for Local {
    fn home(&mut self, _session: SessionId) -> Result<Option<Home>, String> {
        Ok(None)
    }
}

/// The folders this machine has served, and the Hosts this connection opened for
/// them.
pub(crate) struct WorkspaceHosts {
    /// The data root whose `workspaces/` directory names every folder served
    /// here; the same root `bsh acp` derives its own data directory from.
    base: PathBuf,
    /// The folders known when the connection started, refreshed when a lookup
    /// misses.
    roots: Vec<PathBuf>,
    /// One connection per folder already reached: a folder has one Host, and a
    /// second `session/load` of another session in it must not open a second
    /// client (nor subscribe twice).
    reached: Vec<(PathBuf, RuntimeClient)>,
    /// The Hosts this connection started, which it stops when it ends. A Host
    /// it merely attached to belongs to whoever started it.
    started: Vec<crate::runtime::embed::EmbeddedHost>,
}

impl WorkspaceHosts {
    /// Prepare to reach the folders served under `base`.
    pub(crate) fn new(base: PathBuf) -> Self {
        let roots = crate::runtime::cli::known_workspaces_under(&base);
        Self {
            base,
            roots,
            reached: Vec::new(),
            started: Vec::new(),
        }
    }

    /// The folder whose `.bsh/sessions` holds `session`.
    ///
    /// The list read at startup is tried first, then re-read once: an editor
    /// that created the folder's first session after this connection started -
    /// the ordinary case, since the `bsh acp` launch and the session it loads
    /// are seconds apart at most - is in the records by then, and a created
    /// session is only visible once the Host that created it has written it.
    fn holder(&mut self, session: SessionId) -> Option<PathBuf> {
        for pass in 0..2 {
            if let Some(root) = self.roots.iter().find(|root| holds(root, session)) {
                return Some(root.clone());
            }
            if pass == 0 {
                self.refresh();
            }
        }
        None
    }

    /// Add the folders that appeared since the last read.
    fn refresh(&mut self) {
        for root in crate::runtime::cli::known_workspaces_under(&self.base) {
            if !self.roots.contains(&root) {
                self.roots.push(root);
            }
        }
    }
}

impl Workspaces for WorkspaceHosts {
    fn home(&mut self, session: SessionId) -> Result<Option<Home>, String> {
        let Some(root) = self.holder(session) else {
            return Ok(None);
        };
        if let Some((_, client)) = self.reached.iter().find(|(known, _)| *known == root) {
            return Ok(Some(Home {
                root,
                client: client.clone(),
                frames: None,
            }));
        }
        // The folder's own configuration, built exactly as `bsh acp` in that
        // folder builds it: one data directory per folder, so this cannot reach
        // a Host that serves anything else.
        let config = crate::runtime::cli::workspace_config_under(&self.base, &root)?;
        let data_dir = config.data_dir.clone();
        match Authority::open(config).map_err(|error| {
            format!(
                "cannot start the Runtime Host for {}: {error}",
                root.display()
            )
        })? {
            Authority::Started(host) => self.started.push(host),
            Authority::Attached => {}
        }
        let (client, frames) = RuntimeClient::connect(&data_dir, super::server::client_info())
            .map_err(|error| {
                format!(
                    "cannot reach the Runtime Host for {}: {error}",
                    root.display()
                )
            })?;
        client.subscribe(None).map_err(|error| {
            format!(
                "cannot subscribe to the Runtime Host for {}: {error}",
                root.display()
            )
        })?;
        self.reached.push((root.clone(), client.clone()));
        Ok(Some(Home {
            root,
            client,
            frames: Some(frames),
        }))
    }
}

impl Drop for WorkspaceHosts {
    /// Stop the Hosts this connection started.
    ///
    /// An embedded Host lives as long as its owner's process, and this process
    /// is the owner of the ones it started: leaving them running would keep a
    /// Host - and its executor, and its data directory lock - alive after the
    /// editor that caused it was closed, so the next launch in that folder
    /// would attach to a Host nobody drains.
    fn drop(&mut self) {
        for host in self.started.drain(..) {
            host.stop();
        }
    }
}

/// Whether `root`'s store holds `session`.
fn holds(root: &Path, session: SessionId) -> bool {
    crate::store::sessions_dir(root)
        .join(format!("{session}.json"))
        .is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::workspace_record::WorkspaceRecord;

    /// A folder this machine has served, holding one session document.
    ///
    /// The record is what a Host writes on the way up and what a later lookup
    /// reads, so it is written here rather than by starting a Host.
    fn served_folder(base: &Path, name: &str, session: SessionId) -> PathBuf {
        let root = base.join(name);
        let sessions = crate::store::sessions_dir(&root);
        std::fs::create_dir_all(&sessions).expect("the folder's store");
        std::fs::write(sessions.join(format!("{session}.json")), b"{}").expect("the session");
        let data_dir = base.join("workspaces").join(format!("{name}-0000"));
        std::fs::create_dir_all(&data_dir).expect("the data directory");
        WorkspaceRecord {
            root: root.clone(),
            name: name.to_string(),
        }
        .write(&data_dir)
        .expect("the record");
        std::fs::canonicalize(&root).expect("canonical folder")
    }

    #[test]
    fn a_session_is_found_in_the_folder_whose_store_holds_it() {
        let machine = tempfile::tempdir().expect("the data root");
        let held = SessionId::new();
        let unheld = SessionId::new();
        let root = served_folder(machine.path(), "one", held);
        let mut hosts = WorkspaceHosts::new(machine.path().to_path_buf());

        assert_eq!(
            hosts.holder(held),
            Some(root),
            "the folder that holds the document is the one asked for"
        );
        assert_eq!(
            hosts.holder(unheld),
            None,
            "a session no folder holds names no Host"
        );
    }

    #[test]
    fn a_folder_served_after_the_connection_started_is_found_on_the_second_read() {
        let machine = tempfile::tempdir().expect("the data root");
        let mut hosts = WorkspaceHosts::new(machine.path().to_path_buf());
        let session = SessionId::new();
        // The editor created this session's folder after `bsh acp` started, which
        // is the ordinary case: the launch and the load are seconds apart.
        let root = served_folder(machine.path(), "late", session);

        assert_eq!(hosts.holder(session), Some(root));
    }
}
