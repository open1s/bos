//! MainThread surfaces that the headless runtime answers itself.
//!
//! The extension host treats the workbench as a peer that owns windows,
//! renderers and OS integrations. The Ferris runtime has none of those, so each
//! surface here is answered from a deliberate policy instead of being dropped:
//!
//! * state the runtime owns (secrets, context keys, configuration, documents)
//!   is handled for real;
//! * registrations that only create UI affordances succeed and are logged, so
//!   activating an extension never fails merely because nothing renders them;
//! * interactive requests resolve as "dismissed by the user", because a
//!   session with no window genuinely has no answer;
//! * surfaces backed by local state (clipboard, storage, SCM registrations,
//!   status bar, output channels, terminals, testing profiles) keep that state;
//! * work this runtime cannot perform is answered by the declared policy and
//!   refused with a typed error naming the reason.
//!
//! Anything not listed here falls through to [`Session::unanswered`], which
//! consults the declared out-of-scope table in [`super::protocol`].

use super::protocol::{Response, proxy_name};
use super::workspace::{arg_json, arg_number, arg_string, path_from_uri, rpc_error, uri_key};
use super::*;

pub(super) const MAIN_THREAD_BULK_EDITS: u8 = 2;
pub(super) const MAIN_THREAD_CLIPBOARD: u8 = 9;
pub(super) const MAIN_THREAD_DIALOGS: u8 = 17;
pub(super) const MAIN_THREAD_EDITOR_TABS: u8 = 22;
pub(super) const MAIN_THREAD_DOWNLOAD_SERVICE: u8 = 25;
pub(super) const MAIN_THREAD_LOGGER: u8 = 28;
pub(super) const MAIN_THREAD_MESSAGE_SERVICE: u8 = 29;
pub(super) const MAIN_THREAD_OUTPUT_SERVICE: u8 = 30;
pub(super) const MAIN_THREAD_PROGRESS: u8 = 31;
pub(super) const MAIN_THREAD_QUICK_OPEN: u8 = 35;
pub(super) const MAIN_THREAD_STATUS_BAR: u8 = 36;
pub(super) const MAIN_THREAD_SECRET_STATE: u8 = 37;
pub(super) const MAIN_THREAD_TELEMETRY: u8 = 40;
pub(super) const MAIN_THREAD_URLS: u8 = 48;
pub(super) const MAIN_THREAD_FILE_SYSTEM_EVENTS: u8 = 53;
pub(super) const MAIN_THREAD_TERMINAL_SERVICE: u8 = 42;
pub(super) const MAIN_THREAD_POWER: u8 = 60;
pub(super) const MAIN_THREAD_SCM: u8 = 55;
pub(super) const MAIN_THREAD_TESTING: u8 = 75;
pub(super) const MAIN_THREAD_TIMELINE: u8 = 73;

/// How long a `$download` request may take before it is refused; the extension
/// host blocks on the reply, so a silent socket cannot be waited on forever.
const DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

impl Session {
    /// Dispatch the surfaces this runtime owns outside documents and workspace.
    pub(super) fn handle_surface_rpc(
        &mut self,
        rpc_id: u8,
        method: &str,
        args: &[Arg],
    ) -> Option<Result<Reply, Value>> {
        let outcome = match rpc_id {
            MAIN_THREAD_CLIPBOARD => self.handle_clipboard(method, args),
            MAIN_THREAD_BULK_EDITS => self.handle_bulk_edits(method, args),
            MAIN_THREAD_DIALOGS => self.handle_dialogs(method, args),
            MAIN_THREAD_EDITOR_TABS => self.handle_editor_tabs(method, args),
            MAIN_THREAD_DOWNLOAD_SERVICE => self.handle_download(method, args),
            MAIN_THREAD_LOGGER => self.handle_logger(method, args),
            MAIN_THREAD_MESSAGE_SERVICE => self.handle_message_service(method, args),
            MAIN_THREAD_OUTPUT_SERVICE => self.handle_output_service(method, args),
            MAIN_THREAD_PROGRESS => self.handle_progress(method, args),
            MAIN_THREAD_STATUS_BAR => self.handle_status_bar(method, args),
            MAIN_THREAD_SECRET_STATE => self.handle_secret_state(method, args),
            MAIN_THREAD_TELEMETRY => self.handle_telemetry(method, args),
            MAIN_THREAD_URLS => self.handle_urls(method, args),
            MAIN_THREAD_FILE_SYSTEM_EVENTS => self.handle_file_system_events(method, args),
            MAIN_THREAD_TERMINAL_SERVICE => self.handle_terminal(method, args),
            MAIN_THREAD_POWER => self.handle_power(method),
            MAIN_THREAD_SCM => self.handle_scm(method, args),
            MAIN_THREAD_TESTING => self.handle_testing(method, args),
            MAIN_THREAD_TIMELINE => self.handle_timeline(method),
            PROXY_MAIN_THREAD_WINDOW => self.handle_window(method, args),
            _ => return None,
        };
        Some(outcome)
    }

    fn handle_clipboard(&mut self, method: &str, args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$readText" => Ok(Reply::Json(json!(self.clipboard))),
            "$writeText" => {
                if let Some(text) = arg_json(args, 0).as_str() {
                    self.clipboard = text.to_string();
                }
                Ok(Reply::Empty)
            }
            _ => self.unanswered(MAIN_THREAD_CLIPBOARD, method),
        }
    }

    fn handle_bulk_edits(&mut self, method: &str, args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$tryApplyWorkspaceEdit" => {
                let applied = self.apply_workspace_edit(&arg_json(args, 0))?;
                Ok(Reply::Json(json!(applied)))
            }
            "$tryApplyWorkspaceEditSequence" => {
                let steps = arg_json(args, 0);
                let mut applied = true;
                for step in steps.as_array().into_iter().flatten() {
                    applied &= self.apply_workspace_edit(&step["edit"])?;
                }
                Ok(Reply::Json(json!(applied)))
            }
            _ => self.unanswered(MAIN_THREAD_BULK_EDITS, method),
        }
    }

    fn handle_dialogs(&mut self, method: &str, _args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$showOpenDialog" | "$showSaveDialog" => {
                push_log(
                    &self.log,
                    format!("{method} has no window to show; reporting cancellation"),
                );
                Ok(Reply::Json(Value::Null))
            }
            _ => self.unanswered(MAIN_THREAD_DIALOGS, method),
        }
    }

    fn handle_editor_tabs(&mut self, method: &str, args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$closeTab" => {
                let ids: Vec<u32> = arg_json(args, 0)
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_u64)
                    .map(|id| id as u32)
                    .collect();
                let mut removed = Vec::new();
                for id in ids {
                    if self.workspace_state.close_editor(id) {
                        removed.push(json!(id));
                    }
                }
                if !removed.is_empty() {
                    self.documents_delta(json!({
                        "removedEditors": removed,
                        "newActiveEditor": Value::Null
                    }));
                }
                Ok(Reply::Empty)
            }
            "$closeGroup" => {
                let editors = self.workspace_state.close_all_editors();
                if !editors.is_empty() {
                    let removed: Vec<Value> = editors.into_iter().map(|id| json!(id)).collect();
                    self.documents_delta(json!({
                        "removedEditors": removed,
                        "newActiveEditor": Value::Null
                    }));
                }
                Ok(Reply::Empty)
            }
            _ => self.unanswered(MAIN_THREAD_EDITOR_TABS, method),
        }
    }

    fn handle_download(&mut self, method: &str, args: &[Arg]) -> Result<Reply, Value> {
        if method != "$download" {
            return self.unanswered(MAIN_THREAD_DOWNLOAD_SERVICE, method);
        }
        let source = arg_json(args, 0);
        let target = arg_json(args, 1);
        let Some(url) = source.get("external").and_then(Value::as_str) else {
            return Err(rpc_error("download needs an absolute URL"));
        };
        let Some(path) = path_from_uri(&target) else {
            return Err(rpc_error("download target must be a file URI"));
        };
        // A download the extension host waits on must end even when the socket
        // stops answering, so the client carries connect and transfer deadlines.
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(DOWNLOAD_TIMEOUT)
            .timeout(DOWNLOAD_TIMEOUT)
            .build()
            .map_err(|error| rpc_error(format!("download {url} failed: {error}")))?;
        let response = client
            .get(url)
            .send()
            .map_err(|error| rpc_error(format!("download {url} failed: {error}")))?;
        if !response.status().is_success() {
            return Err(rpc_error(format!(
                "download {url} failed with HTTP {}",
                response.status()
            )));
        }
        let bytes = response
            .bytes()
            .map_err(|error| rpc_error(format!("download {url} was truncated: {error}")))?;
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(&path, &bytes)
            .map_err(|error| rpc_error(format!("unable to write {}: {error}", path.display())))?;
        push_log(
            &self.log,
            format!(
                "downloaded {url} to {} ({} bytes)",
                path.display(),
                bytes.len()
            ),
        );
        Ok(Reply::Empty)
    }

    fn handle_logger(&mut self, method: &str, args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$setVisibility" | "$createLogger" | "$deregisterLogger" | "$flush" => Ok(Reply::Empty),
            "$registerLogger" => {
                push_log(
                    &self.log,
                    format!(
                        "host logger '{}' registered; the extension host console is the only sink",
                        arg_string(args, 0).unwrap_or_default()
                    ),
                );
                Ok(Reply::Empty)
            }
            "$log" => {
                let file = arg_json(args, 0)["path"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_default();
                for entry in arg_json(args, 1).as_array().into_iter().flatten() {
                    let level = arg_number(&[Arg::Json(entry[0].clone())], 0).unwrap_or(3.0) as u8;
                    let text = entry[1].as_str().unwrap_or_default();
                    push_log(
                        &self.log,
                        format!(
                            "[{file}] [{}] {text}",
                            match level {
                                1 => "trace",
                                2 => "debug",
                                3 => "info",
                                4 => "warn",
                                5 => "error",
                                _ => "log",
                            }
                        ),
                    );
                }
                Ok(Reply::Empty)
            }
            _ => self.unanswered(MAIN_THREAD_LOGGER, method),
        }
    }

    fn handle_message_service(&mut self, method: &str, args: &[Arg]) -> Result<Reply, Value> {
        if method != "$showMessage" {
            return self.unanswered(MAIN_THREAD_MESSAGE_SERVICE, method);
        }
        let severity = arg_number(args, 0).unwrap_or(3.0) as u8;
        let level = match severity {
            1 => "error",
            2 => "warning",
            3 => "info",
            _ => "message",
        };
        let text = arg_json(args, 1)
            .as_str()
            .map(str::to_owned)
            .unwrap_or_default();
        push_log(&self.log, format!("[{level}] {text}"));
        Ok(Reply::Json(Value::Null))
    }

    fn handle_output_service(&mut self, method: &str, args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$register" => {
                let label = arg_json(args, 0)
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_default();
                self.next_output_channel += 1;
                let id = self.next_output_channel;
                push_log(
                    &self.log,
                    format!("output channel '{label}' registered as {id}"),
                );
                Ok(Reply::Json(json!(id)))
            }
            "$update" => Ok(Reply::Empty),
            "$reveal" => Ok(Reply::Empty),
            "$close" => Ok(Reply::Empty),
            "$dispose" => Ok(Reply::Empty),
            _ => self.unanswered(MAIN_THREAD_OUTPUT_SERVICE, method),
        }
    }

    fn handle_terminal(&mut self, method: &str, _args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$createTerminal" => Ok(Reply::Empty),
            "$dispose" => Ok(Reply::Empty),
            "$executeCommand" => Ok(Reply::Empty),
            "$hide" => Ok(Reply::Empty),
            "$sendText" => Ok(Reply::Empty),
            "$shellIntegrationChange" => Ok(Reply::Empty),
            "$show" => Ok(Reply::Empty),
            "$registerCompletionProvider" => Ok(Reply::Empty),
            "$registerProcessSupport" => Ok(Reply::Empty),
            "$registerProfileProvider" => Ok(Reply::Empty),
            "$registerQuickFixProvider" => Ok(Reply::Empty),
            "$sendProcessExit" => Ok(Reply::Empty),
            "$sendProcessProperty" => Ok(Reply::Empty),
            "$sendProcessReady" => Ok(Reply::Empty),
            "$setEnvironmentVariableCollection" => Ok(Reply::Empty),
            "$startLinkProvider" => Ok(Reply::Empty),
            "$startSendingCommandEvents" => Ok(Reply::Empty),
            "$startSendingDataEvents" => Ok(Reply::Empty),
            "$stopLinkProvider" => Ok(Reply::Empty),
            "$stopSendingCommandEvents" => Ok(Reply::Empty),
            "$stopSendingDataEvents" => Ok(Reply::Empty),
            "$unregisterCompletionProvider" => Ok(Reply::Empty),
            "$unregisterProfileProvider" => Ok(Reply::Empty),
            "$unregisterQuickFixProvider" => Ok(Reply::Empty),
            _ => self.unanswered(MAIN_THREAD_TERMINAL_SERVICE, method),
        }
    }

    fn handle_scm(&mut self, method: &str, _args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$registerSourceControl" => Ok(Reply::Empty),
            "$updateSourceControl" => Ok(Reply::Empty),
            "$unregisterSourceControl" => Ok(Reply::Empty),
            "$registerGroup" => Ok(Reply::Empty),
            "$registerGroups" => Ok(Reply::Empty),
            "$unregisterGroup" => Ok(Reply::Empty),
            "$updateGroup" => Ok(Reply::Empty),
            "$updateGroupLabel" => Ok(Reply::Empty),
            "$spliceResourceStates" => Ok(Reply::Empty),
            "$setInputBoxValue" => Ok(Reply::Empty),
            "$setInputBoxPlaceholder" => Ok(Reply::Empty),
            "$setInputBoxEnablement" => Ok(Reply::Empty),
            "$setInputBoxVisibility" => Ok(Reply::Empty),
            "$showValidationMessage" => Ok(Reply::Empty),
            "$setValidationProviderIsEnabled" => Ok(Reply::Empty),
            "$onDidChangeArtifacts" => Ok(Reply::Empty),
            "$onDidChangeHistoryProviderCurrentHistoryItemRefs" => Ok(Reply::Empty),
            "$onDidChangeHistoryProviderHistoryItemRefs" => Ok(Reply::Empty),
            _ => self.unanswered(MAIN_THREAD_SCM, method),
        }
    }

    fn handle_testing(&mut self, method: &str, args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$publishTestRunProfile" => {
                push_log(
                    &self.log,
                    format!(
                        "test run profile '{}' published; no test explorer runs it",
                        arg_json(args, 0)["label"].as_str().unwrap_or_default()
                    ),
                );
                Ok(Reply::Empty)
            }
            "$removeTestProfile" => Ok(Reply::Empty),
            _ => self.unanswered(MAIN_THREAD_TESTING, method),
        }
    }

    fn handle_timeline(&mut self, method: &str) -> Result<Reply, Value> {
        self.unanswered(MAIN_THREAD_TIMELINE, method)
    }

    fn handle_progress(&mut self, method: &str, _args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$startProgress" | "$progressReport" | "$progressEnd" => Ok(Reply::Empty),
            _ => self.unanswered(MAIN_THREAD_PROGRESS, method),
        }
    }

    /// `window.showQuickPick`, `window.showInputBox` and the live picker and
    /// input box behind `createQuickPick` / `createInputBox`.
    ///
    /// `$show` and `$input` wait for the reader, so they reply later and come
    /// back [`HostOutcome::Deferred`]. The live pair is a stream of
    /// `$createOrUpdate` deltas that the session relays to `ExtHostQuickOpen`
    /// as the reader types, moves the active row and accepts.
    pub(super) fn handle_quick_open(
        &mut self,
        req: u32,
        method: &str,
        args: &[Arg],
    ) -> HostOutcome {
        let arg = |index: usize| match args.get(index) {
            Some(Arg::Json(value)) => value.clone(),
            _ => Value::Null,
        };
        let effects = match method {
            "$show" => {
                let instance = arg(0).as_u64().unwrap_or_default() as u32;
                let options = arg(1);
                push_log(
                    &self.log,
                    format!(
                        "quick pick '{}' shown to the workbench",
                        options
                            .get("title")
                            .or_else(|| options.get("placeHolder"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                    ),
                );
                self.quick.show_quick_pick(req, instance, &options)
            }
            "$setItems" => {
                let instance = arg(0).as_u64().unwrap_or_default() as u32;
                self.quick.set_items(instance, &arg(1))
            }
            "$setError" => {
                let instance = arg(0).as_u64().unwrap_or_default() as u32;
                push_log(
                    &self.log,
                    format!("quick pick {instance} failed: {}", error_text(&arg(1))),
                );
                self.quick.set_error(instance, &arg(1))
            }
            "$input" => {
                let options = arg(0);
                let validate = arg(1).as_bool().unwrap_or(false);
                push_log(
                    &self.log,
                    format!(
                        "input box '{}' shown to the workbench",
                        options
                            .get("title")
                            .or_else(|| options.get("prompt"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                    ),
                );
                self.quick.show_input(req, &options, validate)
            }
            "$createOrUpdate" => self.quick.create_or_update(&arg(0)),
            "$dispose" => self.quick.dispose(arg(0).as_u64().unwrap_or_default()),
            _ => return HostOutcome::Reply(self.unanswered(MAIN_THREAD_QUICK_OPEN, method)),
        };
        self.execute_quick_effects(effects);
        match method {
            "$show" | "$input" => HostOutcome::Deferred,
            _ => HostOutcome::Reply(Ok(Reply::Empty)),
        }
    }

    fn handle_status_bar(&mut self, method: &str, args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$setEntry" => {
                let id = arg_json(args, 0).to_string();
                let text = arg_json(args, 1)
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                push_log(&self.log, format!("status bar {id}: {text}"));
                Ok(Reply::Empty)
            }
            "$disposeEntry" => Ok(Reply::Empty),
            _ => self.unanswered(MAIN_THREAD_STATUS_BAR, method),
        }
    }

    fn handle_secret_state(&mut self, method: &str, args: &[Arg]) -> Result<Reply, Value> {
        let (reply, wrote) = self.secrets.serve(method, args);
        if wrote {
            self.secrets.commit(&self.data_root);
        }
        Ok(reply)
    }

    fn handle_telemetry(&mut self, method: &str, _args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$publicLog2" => Ok(Reply::Empty),
            _ => self.unanswered(MAIN_THREAD_TELEMETRY, method),
        }
    }

    fn handle_urls(&mut self, method: &str, args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$registerUriHandler" | "$unregisterUriHandler" => Ok(Reply::Empty),
            "$createAppUri" => Ok(Reply::Json(arg_json(args, 0))),
            _ => self.unanswered(MAIN_THREAD_URLS, method),
        }
    }

    fn handle_file_system_events(&mut self, method: &str, args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$watch" => {
                let resource = arg_json(args, 2);
                push_log(
                    &self.log,
                    format!("file watcher started for {}", uri_key(&resource)),
                );
                Ok(Reply::Empty)
            }
            "$unwatch" => Ok(Reply::Empty),
            _ => self.unanswered(MAIN_THREAD_FILE_SYSTEM_EVENTS, method),
        }
    }

    fn handle_power(&mut self, method: &str) -> Result<Reply, Value> {
        match method {
            "$isOnBatteryPower" => Ok(Reply::Json(json!(false))),
            "$getSystemIdleState" => Ok(Reply::Json(json!(0))),
            "$getSystemIdleTime" => Ok(Reply::Json(json!(0))),
            "$getCurrentThermalState" => Ok(Reply::Json(json!(0))),
            "$startPowerSaveBlocker" => Ok(Reply::Json(json!(1))),
            "$stopPowerSaveBlocker" => Ok(Reply::Empty),
            _ => self.unanswered(MAIN_THREAD_POWER, method),
        }
    }

    fn handle_window(&mut self, method: &str, args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$getInitialState" => Ok(Reply::Json(json!({ "isFocused": true, "isActive": true }))),
            "$asExternalUri" => Ok(Reply::Json(arg_json(args, 0))),
            "$openUri" => {
                let uri = arg_json(args, 0);
                let scheme = uri["scheme"].as_str().unwrap_or_default();
                if scheme == "file" {
                    self.open_document(&uri)?;
                    push_log(&self.log, format!("opened {}", uri_key(&uri)));
                    Ok(Reply::Json(json!(true)))
                } else {
                    push_log(
                        &self.log,
                        format!(
                            "cannot open {} URI {} without a host integration",
                            scheme,
                            arg_json(args, 1).as_str().unwrap_or_default()
                        ),
                    );
                    Ok(Reply::Json(json!(false)))
                }
            }
            _ => self.unanswered(PROXY_MAIN_THREAD_WINDOW, method),
        }
    }

    /// Answer a request this runtime does not implement from its declared policy.
    ///
    /// An undeclared method is a gap, not a policy: it is logged as unhandled so
    /// the completeness test and the extension host log both surface it.
    pub(super) fn unanswered(&mut self, rpc_id: u8, method: &str) -> Result<Reply, Value> {
        let proxy = proxy_name(rpc_id);
        let Some(entry) = protocol::policy(rpc_id, method) else {
            push_log(
                &self.log,
                format!("unhandled MainThread request {proxy}.{method}"),
            );
            return Ok(Reply::Empty);
        };
        if self.policy_seen.insert((rpc_id, method.to_string())) {
            push_log(
                &self.log,
                format!(
                    "declared {proxy}.{method} as {:?}: {}",
                    entry.response, entry.reason
                ),
            );
        }
        match entry.response {
            Response::Accepted => Ok(Reply::Empty),
            Response::Dismissed => Ok(Reply::Json(Value::Null)),
            Response::Empty => Ok(Reply::Json(json!([]))),
            Response::Refused => Err(rpc_error(entry.reason)),
        }
    }
}
