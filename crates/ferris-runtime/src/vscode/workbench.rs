//! Workbench-side command execution.
//!
//! `MainThreadCommands.$executeCommand` is the extension host asking the
//! *workbench* to run a command. Commands contributed by extensions never
//! reach it: every extension in one host process shares one command registry,
//! so the host resolves those itself. What arrives here is either a built-in
//! editor command (`vscode.open`, `vscode.diff`) or something this runtime
//! genuinely cannot do, such as `workbench.action.showCommands`.
//!
//! Unsupported commands fail loudly. Reporting success would tell an extension
//! that an editor action happened when nothing did.

use super::workspace::rpc_error;
use super::*;

use crate::editor::{EditorDiff, EditorDiffFile, EditorDocument};

/// Contributed commands may run for a while; the host loop keeps pumping.
const FORWARDED_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// The most comparisons one multi-diff request carries to the host.
const MAX_MULTI_DIFF_FILES: usize = 500;

/// Which command ids this runtime can run itself.
///
/// Everything else is a contributed command: the extension host owns that
/// registry, so the request is forwarded there instead of being guessed at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WorkbenchCommand {
    SetContext,
    Open,
    OpenWith,
    Diff,
    Changes,
    MultiDiff,
    SaveAll,
    PickWorkspaceFolder,
    Forward,
}

impl WorkbenchCommand {
    /// The extension host serves the public API commands itself and rewrites
    /// them to the workbench ids (`vscode.diff` becomes `_workbench.diff`)
    /// before calling `$executeCommand`, so both spellings arrive here.
    pub(super) fn parse(command: &str) -> Self {
        match command {
            "setContext" | "_setContext" => Self::SetContext,
            "vscode.open" | "_workbench.open" => Self::Open,
            "vscode.openWith" | "_workbench.openWith" => Self::OpenWith,
            "vscode.diff" | "_workbench.diff" => Self::Diff,
            "vscode.changes" | "_workbench.changes" => Self::Changes,
            "_workbench.openMultiDiffEditor" => Self::MultiDiff,
            "workbench.action.files.saveAll" => Self::SaveAll,
            "_workbench.pickWorkspaceFolder" => Self::PickWorkspaceFolder,
            _ => Self::Forward,
        }
    }
}

/// Whether the host replied that no extension registers this command.
fn host_lacks_command(error: &Value, command: &str) -> bool {
    let missing = format!("Contributed command '{command}' does not exist.");
    error["message"]
        .as_str()
        .is_some_and(|message| message.contains(&missing))
        || error["stack"]
            .as_str()
            .is_some_and(|stack| stack.contains(&missing))
}

/// Command id prefixes owned by VS Code's workbench, not by an extension.
///
/// The extension host has no handler for these because a real workbench runs
/// them against its windows and views. Accepting them as no-ops matches what
/// VS Code does when the precondition they serve is false.
const BUILTIN_COMMAND_PREFIXES: &[&str] = &[
    "workbench.",
    "_workbench.",
    "_open.",
    "vscode.",
    "_vscode.",
    "editor.",
    "_editor.",
    "notebook.",
    "_notebook.",
    "chat.",
    "_chat.",
    "terminal.",
    "_terminal.",
    "debug.",
    "_debug.",
    "tasks.",
    "_tasks.",
    "git.",
    "scm.",
];

/// Whether the id belongs to VS Code's built-in command surface.
fn is_builtin_command(command: &str) -> bool {
    BUILTIN_COMMAND_PREFIXES
        .iter()
        .any(|prefix| command.starts_with(prefix))
}

/// Whether a command is the workbench-generated focus action for a view the
/// package declares. A view's focus command is not contributed or registered;
/// the workbench creates it for every view id.
fn is_declared_view_focus(command: &str, description: &Value) -> bool {
    let Some(view) = command.strip_suffix(".focus") else {
        return false;
    };
    declared_view_ids(description).iter().any(|id| id == view)
}

/// Which context keys extensions have set through `setContext`.
#[derive(Default, Debug, Clone, PartialEq)]
pub(super) struct ContextKeys {
    values: BTreeMap<String, Value>,
}

impl ContextKeys {
    pub(super) fn set(&mut self, key: &str, value: Value) {
        if value.is_null() {
            self.values.remove(key);
        } else {
            self.values.insert(key.to_string(), value);
        }
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = &String> {
        self.values.keys()
    }

    /// The keys and their values as one JSON object, for a reader that needs
    /// the whole context at once, such as a webview context menu.
    pub(super) fn snapshot(&self) -> Value {
        Value::Object(
            self.values
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        )
    }
}

impl Session {
    /// Read one side of a comparison: open the URI so the extension resolves
    /// its content provider, then hand back the text that came out.
    fn editor_document(&mut self, uri: &Value) -> Result<EditorDocument, Value> {
        let key = self.open_document(uri)?;
        let text = self.workspace_state.document_text(&key).unwrap_or_default();
        Ok(EditorDocument {
            label: workspace::display_path(uri, self.workspace.as_deref()),
            text,
        })
    }

    /// One comparison from the two URIs a diff command named. A side left out
    /// is the absent file: `/dev/null` on that end of the patch.
    fn editor_diff_file(
        &mut self,
        original: Option<&Value>,
        modified: Option<&Value>,
    ) -> Result<EditorDiffFile, Value> {
        let present = |uri: Option<&Value>| uri.filter(|uri| !uri.is_null()).cloned();
        let original = present(original);
        let modified = present(modified);
        let path = modified
            .as_ref()
            .or(original.as_ref())
            .map(|uri| workspace::display_path(uri, self.workspace.as_deref()))
            .unwrap_or_default();
        let original = match original {
            Some(uri) => Some(self.editor_document(&uri)?),
            None => None,
        };
        let modified = match modified {
            Some(uri) => Some(self.editor_document(&uri)?),
            None => None,
        };
        Ok(EditorDiffFile {
            path,
            original,
            modified,
        })
    }

    /// Queue one diff for the host to show. An empty request is not a diff.
    fn queue_editor_diff(&mut self, title: Option<&Value>, files: Vec<EditorDiffFile>) {
        if files.is_empty() {
            return;
        }
        let title = title
            .and_then(Value::as_str)
            .filter(|title| !title.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| files[0].path.clone());
        let diff = EditorDiff { title, files };
        match self.editor_diffs.lock() {
            Ok(mut queued) => queued.push(diff),
            Err(_) => log::warn!("the editor diff queue was poisoned"),
        }
    }

    /// Run one workbench command on behalf of the extension host.
    pub(super) fn execute_workbench_command(
        &mut self,
        command: &Value,
        args: &Value,
    ) -> Result<Reply, Value> {
        let Some(command) = command.as_str() else {
            return Err(rpc_error("$executeCommand needs a command id"));
        };
        let args: Vec<Value> = match args {
            Value::Array(items) => items.clone(),
            Value::Null => Vec::new(),
            other => vec![other.clone()],
        };
        push_log(&self.log, format!("workbench command {command} {args:?}"));
        match WorkbenchCommand::parse(command) {
            WorkbenchCommand::SetContext => {
                let (Some(key), Some(value)) = (args.first(), args.get(1)) else {
                    return Err(rpc_error("setContext needs a key and a value"));
                };
                let Some(key) = key.as_str() else {
                    return Err(rpc_error("setContext needs a string key"));
                };
                self.context_keys.set(key, value.clone());
                push_log(
                    &self.log,
                    format!(
                        "context key '{key}' = {value} ({} keys set)",
                        self.context_keys.keys().count()
                    ),
                );
                Ok(Reply::Empty)
            }
            WorkbenchCommand::Open | WorkbenchCommand::OpenWith => {
                let Some(uri) = args.first() else {
                    return Err(rpc_error(format!("{command} needs a resource")));
                };
                self.open_document(uri)?;
                self.queue_editor_open(uri);
                Ok(Reply::Empty)
            }
            WorkbenchCommand::Diff => {
                let (Some(left), Some(right)) = (args.first(), args.get(1)) else {
                    return Err(rpc_error("vscode.diff needs two resources"));
                };
                let file = self.editor_diff_file(Some(left), Some(right))?;
                self.queue_editor_diff(args.get(2), vec![file]);
                Ok(Reply::Empty)
            }
            WorkbenchCommand::Changes => {
                let (Some(title), Some(resources)) = (args.first(), args.get(1)) else {
                    return Err(rpc_error(
                        "vscode.changes needs a title and a resource list",
                    ));
                };
                let resources = resources.as_array().cloned().unwrap_or_default();
                let mut files = Vec::new();
                for resource in resources.iter().take(MAX_MULTI_DIFF_FILES) {
                    // `[label, original, modified]`, either side absent for an
                    // added or a removed file.
                    let entries = resource.as_array().cloned().unwrap_or_default();
                    let mut file = self.editor_diff_file(entries.get(1), entries.get(2))?;
                    if let Some(label) = entries.first().filter(|label| !label.is_null()) {
                        file.path = workspace::display_path(label, self.workspace.as_deref());
                    }
                    files.push(file);
                }
                self.queue_editor_diff(Some(title), files);
                Ok(Reply::Empty)
            }
            WorkbenchCommand::MultiDiff => {
                let options = args.first().cloned().unwrap_or(Value::Null);
                let resources = options["resources"].as_array().cloned().unwrap_or_default();
                let mut files = Vec::new();
                for resource in resources.iter().take(MAX_MULTI_DIFF_FILES) {
                    files.push(self.editor_diff_file(
                        resource.get("originalUri"),
                        resource.get("modifiedUri"),
                    )?);
                }
                self.queue_editor_diff(options.get("title"), files);
                Ok(Reply::Empty)
            }
            WorkbenchCommand::SaveAll => self.save_all_documents(),
            WorkbenchCommand::PickWorkspaceFolder => {
                let folder = self.workspace.as_ref().map(|path| {
                    json!({
                        "uri": file_uri(path),
                        "name": path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or_default(),
                    })
                });
                Ok(match folder {
                    Some(folder) => Reply::Json(folder),
                    None => Reply::Json(Value::Null),
                })
            }
            WorkbenchCommand::Forward => {
                // Not a command this runtime runs itself: the extension host
                // owns the registry of contributed commands, so forward it
                // there and relay the result. That is what a workbench does
                // for any command it does not own.
                let mut forwarded = vec![json!(command)];
                forwarded.extend(args.iter().cloned());
                match self.call_checked(
                    "ExtHostCommands",
                    "$executeContributedCommand",
                    forwarded.into_iter().map(Arg::from_value).collect(),
                    FORWARDED_COMMAND_TIMEOUT,
                ) {
                    Ok(reply) => Ok(reply),
                    Err(CallFailure::Host(Some(error))) if host_lacks_command(&error, command) => {
                        if is_builtin_command(command)
                            || is_declared_view_focus(command, &self.description)
                        {
                            // A VS Code built-in or generated view command,
                            // which a real workbench runs against a window.
                            // Without one there is nothing to act on, so it
                            // resolves the way VS Code answers a command whose
                            // precondition fails: with no effect.
                            push_log(
                                &self.log,
                                format!(
                                    "built-in command '{command}' has no workbench window here; accepted as a no-op"
                                ),
                            );
                            Ok(Reply::Empty)
                        } else {
                            let error = error_text(&error);
                            push_log(&self.log, format!("unknown command '{command}': {error}"));
                            Err(rpc_error(format!("command '{command}' failed: {error}")))
                        }
                    }
                    Err(failure) => {
                        let error = failure.describe(
                            "ExtHostCommands",
                            "$executeContributedCommand",
                            &self.log,
                        );
                        push_log(
                            &self.log,
                            format!("forwarded command '{command}' failed: {error}"),
                        );
                        Err(rpc_error(format!("command '{command}' failed: {error}")))
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_keys_track_and_clear_values() {
        let mut keys = ContextKeys::default();
        keys.set("visualjj.hasRepo", json!(true));
        keys.set("visualjj.count", json!(3));
        assert_eq!(keys.keys().count(), 2);
        keys.set("visualjj.count", Value::Null);
        assert_eq!(keys.keys().count(), 1);
        assert_eq!(
            keys.keys().cloned().collect::<Vec<_>>(),
            vec!["visualjj.hasRepo".to_string()]
        );
    }

    #[test]
    fn built_in_commands_are_not_forwarded() {
        for (command, expected) in [
            ("setContext", WorkbenchCommand::SetContext),
            ("vscode.open", WorkbenchCommand::Open),
            ("vscode.openWith", WorkbenchCommand::OpenWith),
            ("vscode.diff", WorkbenchCommand::Diff),
            ("vscode.changes", WorkbenchCommand::Changes),
            // The ids the extension host rewrites those API commands to.
            ("_setContext", WorkbenchCommand::SetContext),
            ("_workbench.open", WorkbenchCommand::Open),
            ("_workbench.openWith", WorkbenchCommand::OpenWith),
            ("_workbench.diff", WorkbenchCommand::Diff),
            ("_workbench.changes", WorkbenchCommand::Changes),
            (
                "_workbench.openMultiDiffEditor",
                WorkbenchCommand::MultiDiff,
            ),
            ("workbench.action.files.saveAll", WorkbenchCommand::SaveAll),
            (
                "_workbench.pickWorkspaceFolder",
                WorkbenchCommand::PickWorkspaceFolder,
            ),
        ] {
            assert_eq!(WorkbenchCommand::parse(command), expected, "{command}");
        }
    }

    #[test]
    fn host_error_names_the_missing_command() {
        let command = "workbench.action.lockEditorGroup";
        let error = json!({
            "name": "Error",
            "message": format!("Contributed command '{command}' does not exist."),
        });
        assert!(host_lacks_command(&error, command));
        assert!(!host_lacks_command(&error, "visualjj.isl.focus"));
        assert!(!host_lacks_command(&json!("other"), command));
    }

    #[test]
    fn built_in_commands_are_told_apart_from_contributed_ids() {
        for command in [
            "workbench.action.lockEditorGroup",
            "workbench.action.files.save",
            "editor.action.formatDocument",
            "terminal.action.focus",
            "notebook.cell.execute",
            "_workbench.action.openSettings",
            "_open.mergeEditor",
        ] {
            assert!(is_builtin_command(command), "{command}");
        }
        for command in ["visualjj.isl.focus", "git-graph.open", "workbenchish.run"] {
            assert!(!is_builtin_command(command), "{command}");
        }
    }

    #[test]
    fn contributed_commands_are_forwarded_to_the_host() {
        for command in [
            "visualjj.isl.focus",
            "workbench.action.showCommands",
            "editor.action.formatDocument",
            "setContext.fake",
        ] {
            assert_eq!(WorkbenchCommand::parse(command), WorkbenchCommand::Forward);
        }
    }
}
