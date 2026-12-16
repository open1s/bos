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

/// Contributed commands may run for a while; the host loop keeps pumping.
const FORWARDED_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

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
    SaveAll,
    PickWorkspaceFolder,
    Forward,
}

impl WorkbenchCommand {
    pub(super) fn parse(command: &str) -> Self {
        match command {
            "setContext" => Self::SetContext,
            "vscode.open" => Self::Open,
            "vscode.openWith" => Self::OpenWith,
            "vscode.diff" => Self::Diff,
            "workbench.action.files.saveAll" => Self::SaveAll,
            "_workbench.pickWorkspaceFolder" => Self::PickWorkspaceFolder,
            _ => Self::Forward,
        }
    }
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
}

impl Session {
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
                Ok(Reply::Empty)
            }
            WorkbenchCommand::Diff => {
                for uri in args.iter().take(2) {
                    self.open_document(uri)?;
                }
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
                // Not a workbench command: the extension host owns the registry
                // of contributed commands, so forward it there and relay the
                // result. That is what a workbench does for any command it does
                // not own, and it keeps extension-to-extension commands working.
                let mut forwarded = vec![json!(command)];
                forwarded.extend(args.iter().cloned());
                let reply = self
                    .call(
                        "ExtHostCommands",
                        "$executeContributedCommand",
                        forwarded.into_iter().map(Arg::from_value).collect(),
                        FORWARDED_COMMAND_TIMEOUT,
                    )
                    .map_err(|error| {
                        push_log(
                            &self.log,
                            format!("forwarded command '{command}' failed: {error}"),
                        );
                        rpc_error(format!("command '{command}' failed: {error}"))
                    })?;
                Ok(reply)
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
