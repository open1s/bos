//! Which folder a data directory serves, durably.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The folder one data directory serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WorkspaceRecord {
    /// Canonical root the Host serves.
    pub root: PathBuf,
    /// The name the Store tags this workspace's sessions with. Diagnostics only:
    /// the root is what resolves, and a name is not unique.
    pub name: String,
}

impl WorkspaceRecord {
    /// The record's file name inside a data directory.
    pub(crate) const FILE: &'static str = "workspace.json";

    /// Write this record into `data_dir`.
    pub(crate) fn write(&self, data_dir: &Path) -> io::Result<()> {
        let text = serde_json::to_vec_pretty(self)
            .map_err(|error| io::Error::other(format!("workspace record: {error}")))?;
        hostkit::fspriv::write_private(&data_dir.join(Self::FILE), &text)
    }

    /// The record `data_dir` carries, when it has one.
    pub(crate) fn read(data_dir: &Path) -> Option<Self> {
        let bytes = std::fs::read(data_dir.join(Self::FILE)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }
}

/// Every workspace root the data directories under `base` name, sorted.
pub(crate) fn known_roots(base: &Path) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let Ok(entries) = std::fs::read_dir(base.join("workspaces")) else {
        return roots;
    };
    for entry in entries.flatten() {
        let Some(record) = WorkspaceRecord::read(&entry.path()) else {
            continue;
        };
        let root = std::fs::canonicalize(&record.root).unwrap_or(record.root);
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots.sort();
    roots
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_round_trips_and_names_its_root() {
        let dir = tempfile::tempdir().unwrap();
        let record = WorkspaceRecord {
            root: PathBuf::from("/tmp/one"),
            name: "one".to_string(),
        };
        record.write(dir.path()).unwrap();
        assert_eq!(WorkspaceRecord::read(dir.path()), Some(record));
    }

    #[test]
    fn a_directory_without_a_record_names_no_folder() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(WorkspaceRecord::read(dir.path()), None);
    }

    #[test]
    fn known_roots_lists_every_recorded_workspace_once() {
        let base = tempfile::tempdir().unwrap();
        let workspaces = base.path().join("workspaces");
        let one = workspaces.join("workspace-one");
        let two = workspaces.join("workspace-two");
        std::fs::create_dir_all(&one).unwrap();
        std::fs::create_dir_all(&two).unwrap();
        // A second data directory for the same folder - what a renamed data
        // directory leaves behind - does not duplicate the root.
        let again = workspaces.join("workspace-one-again");
        std::fs::create_dir_all(&again).unwrap();
        for (dir, root) in [(&one, "/tmp/one"), (&two, "/tmp/two"), (&again, "/tmp/one")] {
            WorkspaceRecord {
                root: PathBuf::from(root),
                name: "n".to_string(),
            }
            .write(dir)
            .unwrap();
        }
        // Not a workspace data directory: no record, no root.
        std::fs::create_dir_all(workspaces.join("stray")).unwrap();
        assert_eq!(
            known_roots(base.path()),
            vec![PathBuf::from("/tmp/one"), PathBuf::from("/tmp/two")]
        );
    }
}
