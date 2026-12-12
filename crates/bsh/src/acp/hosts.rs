//! The Host that serves a workspace this connection was not started in.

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
pub(crate) trait Workspaces {
    /// The Host that serves `session`'s folder, opened or attached on the way.
    fn home(&mut self, session: SessionId) -> Result<Option<Home>, String>;
}

/// The answer for a connection that serves one folder and nothing else.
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
