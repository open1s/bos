//! `workspace.applyEdit` support.
//!
//! `MainThreadBulkEdits.$tryApplyWorkspaceEdit` carries a serialized
//! `WorkspaceEdit`: document edits grouped per resource plus optional file
//! operations. The runtime applies them to the documents it owns and returns
//! whether the whole edit landed; a version mismatch means `false`, which is
//! how VS Code tells an extension that its edit was based on stale state.

use super::workspace::{canonical_uri, path_from_uri, rpc_error};
use super::*;

/// One resource's worth of text edits inside a `WorkspaceEdit`.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ResourceEdits {
    pub resource: Value,
    pub version: Option<i64>,
    pub edits: Vec<Value>,
}

/// File operations requested alongside the text edits.
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct FileOperations {
    /// `(path, overwrite)` pairs.
    pub create: Vec<(PathBuf, bool)>,
    pub rename: Vec<(PathBuf, PathBuf)>,
    pub delete: Vec<PathBuf>,
}

/// Split a serialized `WorkspaceEdit` into document edits and file operations.
pub(super) fn parse_workspace_edit(edit: &Value) -> (Vec<ResourceEdits>, FileOperations) {
    let mut resources = Vec::new();
    for entry in edit
        .get("edits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let resource = entry.get("resource").cloned().unwrap_or(Value::Null);
        resources.push(ResourceEdits {
            version: entry.get("versionId").and_then(Value::as_i64),
            edits: entry
                .get("edits")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            resource,
        });
    }
    let mut operations = FileOperations::default();
    let Some(operations_value) = edit.get("fileOperations") else {
        return (resources, operations);
    };
    let each = |name: &str| -> Vec<Value> {
        operations_value
            .get(name)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    for create in each("create") {
        let Some(path) = create
            .get("uri")
            .and_then(|uri| path_from_uri(&canonical_uri(uri)))
        else {
            continue;
        };
        let overwrite = create["options"]["overwrite"].as_bool().unwrap_or(false);
        operations.create.push((path, overwrite));
    }
    for rename in each("rename") {
        let Some(old) = rename
            .get("oldUri")
            .and_then(|uri| path_from_uri(&canonical_uri(uri)))
        else {
            continue;
        };
        let Some(new) = rename
            .get("newUri")
            .and_then(|uri| path_from_uri(&canonical_uri(uri)))
        else {
            continue;
        };
        operations.rename.push((old, new));
    }
    for delete in each("delete") {
        let Some(path) = delete
            .get("uri")
            .and_then(|uri| path_from_uri(&canonical_uri(uri)))
        else {
            continue;
        };
        operations.delete.push(path);
    }
    (resources, operations)
}

impl Session {
    /// Apply one serialized `WorkspaceEdit`, returning whether it fully landed.
    pub(super) fn apply_workspace_edit(&mut self, edit: &Value) -> Result<bool, Value> {
        let (resources, operations) = parse_workspace_edit(edit);
        let mut applied = true;
        for resource in resources {
            let key = self.open_document(&resource.resource)?;
            let version = match resource.version {
                Some(version) => version,
                None => self
                    .workspace_state
                    .document_version(&key)
                    .ok_or_else(|| rpc_error("document vanished before its edit"))?,
            };
            if resource.edits.is_empty() {
                continue;
            }
            applied &= self.apply_edits_to_document(&key, version, resource.edits, &Value::Null)?;
        }
        self.apply_file_operations(&operations)?;
        Ok(applied)
    }

    fn apply_file_operations(&mut self, operations: &FileOperations) -> Result<(), Value> {
        for (path, overwrite) in &operations.create {
            if path.exists() && !overwrite {
                continue;
            }
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(path, b"").map_err(|error| {
                rpc_error(format!("unable to create {}: {error}", path.display()))
            })?;
        }
        for (old, new) in &operations.rename {
            if let Some(parent) = new.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::rename(old, new).map_err(|error| {
                rpc_error(format!(
                    "unable to rename {} to {}: {error}",
                    old.display(),
                    new.display()
                ))
            })?;
        }
        for path in &operations.delete {
            let result = if path.is_dir() {
                std::fs::remove_dir_all(path)
            } else {
                std::fs::remove_file(path)
            };
            result.map_err(|error| {
                rpc_error(format!("unable to delete {}: {error}", path.display()))
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_uri(path: &str) -> Value {
        json!({ "$mid": 1, "scheme": "file", "authority": "", "path": path, "query": "", "fragment": "" })
    }

    #[test]
    fn parses_document_edits_and_file_operations() {
        let edit = json!({
            "edits": [{
                "resource": file_uri("/tmp/work/a.jj"),
                "versionId": 7,
                "edits": [
                    {
                        "range": {
                            "startLineNumber": 1,
                            "startColumn": 1,
                            "endLineNumber": 1,
                            "endColumn": 3
                        },
                        "text": "jj"
                    }
                ],
                "modelVersionId": 7
            }],
            "fileOperations": {
                "create": [{ "uri": file_uri("/tmp/work/b.jj"), "options": { "overwrite": true } }],
                "rename": [{
                    "oldUri": file_uri("/tmp/work/c.jj"),
                    "newUri": file_uri("/tmp/work/d.jj"),
                    "options": { "overwrite": false }
                }],
                "delete": [{ "uri": file_uri("/tmp/work/e.jj"), "options": { "recursive": false } }]
            }
        });
        let (resources, operations) = parse_workspace_edit(&edit);
        assert_eq!(resources.len(), 1);
        assert_eq!(resources[0].version, Some(7));
        assert_eq!(resources[0].edits.len(), 1);
        assert_eq!(
            operations.create,
            vec![(PathBuf::from("/tmp/work/b.jj"), true)]
        );
        assert_eq!(
            operations.rename,
            vec![(
                PathBuf::from("/tmp/work/c.jj"),
                PathBuf::from("/tmp/work/d.jj")
            )]
        );
        assert_eq!(operations.delete, vec![PathBuf::from("/tmp/work/e.jj")]);
    }

    #[test]
    fn an_edit_without_operations_parses_to_empty_operations() {
        let (resources, operations) = parse_workspace_edit(&json!({ "edits": [] }));
        assert!(resources.is_empty());
        assert_eq!(operations, FileOperations::default());
    }
}
