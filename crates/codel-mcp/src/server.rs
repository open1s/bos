//! Minimal MCP stdio server over the codel candidate graph.
//!
//! The server speaks newline-delimited JSON-RPC, exposes six tools, and indexes
//! one workspace lazily on the first tool call. Workspace identity comes from
//! the host context; the root comes from host context or MCP roots and is always
//! re-canonicalized by WorkspaceDescriptor.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};

use codel::{
    AffectedOptions, AnswerBudget, CodeGraph, DEFAULT_ANSWER_TOKENS, EdgeKind, NodeId, PathOptions,
    SourceIndexStatus, WorkspaceId,
};
use serde_json::{Value, json};

use crate::cache::{AnswerKey, Answers};
use crate::documents::Documents;
use crate::protocol::{PROTOCOL_VERSION, error, success, tool_definitions};
use crate::workspace::{
    HostContext, WorkspaceGraph, load_workspace, manifest_digest, parse_host_context,
    patch_workspace, rebuild_workspace, roots_from_value,
};

/// How long an explicit-root graph is served without re-walking the workspace.
///
/// A tool call that names its root is the common case, and rebuilding the graph
/// behind it costs a walk plus a store load. Inside the window the graph is
/// served as it stands so a burst of calls - search, inspect, analyze - reads
/// one build; after it, one walk decides whether the graph is still current.
const SCOPED_CACHE_TTL: Duration = Duration::from_secs(2);

/// A graph held for an explicit root, with the fingerprint it was built from.
struct ScopedGraph {
    graph: WorkspaceGraph,
    digest: String,
    checked: Instant,
}

/// One MCP server over a generic writer.
pub struct McpServer<W: Write> {
    writer: W,
    initialized: bool,
    roots_capable: bool,
    roots_request_id: Option<u64>,
    roots: Vec<PathBuf>,
    roots_error: Option<String>,
    host: Option<HostContext>,
    workspaces: BTreeMap<PathBuf, HostContext>,
    scoped_graphs: BTreeMap<PathBuf, ScopedGraph>,
    scip_index: Option<PathBuf>,
    next_request_id: u64,
    allow_roots: bool,
    host_explicit: bool,
    identity_source: &'static str,
    watch_enabled: bool,
    dirty: Arc<AtomicBool>,
    watcher: Option<RecommendedWatcher>,
    documents: Documents,
    answers: Answers,
}

impl<W: Write> McpServer<W> {
    /// Create an uninitialized server.
    pub fn new(writer: W) -> Self {
        Self {
            writer,
            initialized: false,
            roots_capable: false,
            roots_request_id: None,
            roots: Vec::new(),
            roots_error: None,
            host: None,
            workspaces: BTreeMap::new(),
            scoped_graphs: BTreeMap::new(),
            scip_index: None,
            next_request_id: 1,
            allow_roots: true,
            host_explicit: false,
            identity_source: "fallback",
            watch_enabled: false,
            dirty: Arc::new(AtomicBool::new(false)),
            watcher: None,
            documents: Documents::new(),
            answers: Answers::new(),
        }
    }

    /// Enable filesystem watching for the selected workspace root.
    pub fn enable_watch(&mut self) {
        self.watch_enabled = true;
        if let Some(root) = self.host.as_ref().and_then(|host| host.root.clone()) {
            self.start_watcher(&root);
        }
    }

    fn start_watcher(&mut self, root: &std::path::Path) {
        if self.watcher.is_some() {
            return;
        }
        let dirty = Arc::clone(&self.dirty);
        let watch_root = root.to_path_buf();
        let watcher = RecommendedWatcher::new(
            move |result: notify::Result<notify::Event>| {
                if let Ok(event) = &result
                    && std::env::var_os("CODEL_TRACE_CACHE").is_some()
                {
                    eprintln!(
                        "codel-trace: watch event kind={:?} paths={:?}",
                        event.kind,
                        &event.paths[..event.paths.len().min(3)]
                    );
                }
                if let Ok(event) = &result
                    && event
                        .paths
                        .iter()
                        .any(|path| is_source_change(&watch_root, path))
                {
                    dirty.store(true, Ordering::SeqCst);
                }
            },
            notify::Config::default(),
        );
        let Ok(mut watcher) = watcher else {
            return;
        };
        if watcher.watch(root, RecursiveMode::Recursive).is_err() {
            return;
        }
        self.watcher = Some(watcher);
    }

    /// Disable the server-to-client roots/list request.
    ///
    /// HTTP transport cannot push that request as a standalone response, so the
    /// HTTP launcher requires a host context root instead.
    pub fn disable_roots(&mut self) {
        self.allow_roots = false;
        self.roots_capable = false;
    }

    /// Drain bytes written by the last handled message.
    ///
    /// Only available for the buffered writer used by the HTTP transport.
    pub fn take_output(&mut self) -> Vec<u8>
    where
        W: Default + Into<Vec<u8>>,
    {
        let output: W = std::mem::take(&mut self.writer);
        output.into()
    }

    /// Seed host context from the process environment.
    ///
    /// The MCP initialize host context overrides this. This is for standalone
    /// launches where the client cannot send codel metadata.
    pub fn set_host(&mut self, host: HostContext) {
        self.host_explicit = true;
        self.identity_source = "host";
        if let Some(root) = host.root.as_deref() {
            self.workspaces.insert(canonical_key(root), host.clone());
        }
        if self.watch_enabled
            && let Some(root) = host.root.clone()
        {
            self.start_watcher(&root);
        }
        self.host = Some(host);
        self.scoped_graphs.clear();
    }

    /// Write one JSON-RPC message.
    pub fn send(&mut self, message: Value) -> Result<(), String> {
        serde_json::to_writer(&mut self.writer, &message)
            .map_err(|error| format!("serialize response: {error}"))?;
        self.writer
            .write_all(b"\n")
            .map_err(|error| format!("write response: {error}"))?;
        self.writer
            .flush()
            .map_err(|error| format!("flush response: {error}"))
    }

    /// Handle one decoded JSON-RPC message.
    pub fn handle(&mut self, message: Value) -> Result<(), String> {
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            if message.get("result").is_some() || message.get("error").is_some() {
                self.handle_response(&message);
            }
            return Ok(());
        };
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        let params = message.get("params").cloned().unwrap_or_else(|| json!({}));

        match method {
            "initialize" => self.initialize(id, &params),
            "notifications/initialized" => {
                self.initialized = true;
                if self.roots_capable && self.roots.is_empty() {
                    self.request_roots()?;
                }
                Ok(())
            }
            "notifications/roots/list_changed" => {
                self.roots.clear();
                self.scoped_graphs.clear();
                if self.roots_capable {
                    self.request_roots()?;
                }
                Ok(())
            }
            "tools/list" => self.send(success(id, tool_definitions())),
            "tools/call" => {
                if !self.initialized {
                    return self.send(error(id, -32002, "server is not initialized"));
                }
                let result = self.dispatch_tool(&params);
                self.send(success(id, result))
            }
            "ping" => self.send(success(id, json!({}))),
            _ if id.is_null() => Ok(()),
            other => self.send(error(id, -32601, format!("unknown method: {other}"))),
        }
    }

    fn initialize(&mut self, id: Value, params: &Value) -> Result<(), String> {
        match parse_host_context(params) {
            Ok(Some(host)) => {
                if let Some(root) = host.root.as_deref() {
                    self.workspaces.insert(canonical_key(root), host.clone());
                }
                self.host = Some(host);
                self.host_explicit = true;
                self.identity_source = "host";
                self.scoped_graphs.clear();
            }
            Ok(None) => {}
            Err(message) => return self.send(error(id, -32602, message)),
        }
        self.roots_capable = self.allow_roots
            && params
                .get("capabilities")
                .and_then(|capabilities| capabilities.get("roots"))
                .is_some();
        self.send(success(
            id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {"tools": {}},
                "serverInfo": {
                    "name": "codel-mcp",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "instructions": "ALWAYS call help first. Then ALWAYS pass the absolute workspace root as root on search, ast_query, inspect, analyze, and export. Use workspace action=list to discover roots; only list/help/identity may omit root. Every response echoes workspace {workspaceId,label,root}.",
            }),
        ))
    }

    fn handle_response(&mut self, message: &Value) {
        let Some(id) = message.get("id").and_then(Value::as_u64) else {
            return;
        };
        if self.roots_request_id != Some(id) {
            return;
        }
        self.roots_request_id = None;
        if let Some(result) = message.get("result") {
            match roots_from_value(result) {
                Ok(roots) => {
                    self.roots = roots;
                    self.roots_error = None;
                    self.scoped_graphs.clear();
                }
                Err(error) => self.roots_error = Some(error),
            }
        } else if let Some(error) = message.get("error") {
            let detail = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("roots/list failed");
            self.roots_error = Some(detail.to_owned());
        }
    }

    fn request_roots(&mut self) -> Result<(), String> {
        if self.roots_request_id.is_some() {
            return Ok(());
        }
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        self.roots_request_id = Some(id);
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "roots/list",
            "params": {},
        }))
    }

    fn dispatch_tool(&mut self, params: &Value) -> Value {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        match self.call_tool(name, &arguments) {
            Ok(value) => tool_result(value, false),
            Err(message) => tool_result(json!({"error": message}), true),
        }
    }

    fn call_tool(&mut self, name: &str, arguments: &Value) -> Result<Value, String> {
        #[cfg(not(test))]
        if !is_public_tool(name) {
            return Err(format!("unknown tool: {name}"));
        }
        let mut result = self.call_tool_inner(name, arguments)?;
        if let (Some(object), Ok(workspace)) = (result.as_object_mut(), self.workspace_identity()) {
            object.entry("workspace").or_insert_with(|| workspace);
        }
        Ok(result)
    }

    fn call_tool_inner(&mut self, name: &str, arguments: &Value) -> Result<Value, String> {
        match name {
            "help" => {
                let topic = arguments
                    .get("topic")
                    .and_then(Value::as_str)
                    .unwrap_or("overview");
                Ok(tool_help(topic))
            }
            "search" => {
                require_root(arguments)?;
                self.call_tool_inner("query", arguments)
            }
            "ast_query" => {
                require_root(arguments)?;
                let path = required_str(arguments, "path")?;
                let path = crate::ast::safe_relative(path)
                    .ok_or_else(|| "path must be workspace-relative".to_owned())?;
                let query = arguments.get("query").and_then(Value::as_str);
                let preset = arguments
                    .get("preset")
                    .and_then(Value::as_str)
                    .unwrap_or("functions");
                let captures = arguments
                    .get("captures")
                    .and_then(Value::as_array)
                    .map(|values| {
                        values
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let max = optional_usize(arguments, "max", 50)?.clamp(1, 500);
                let documents = self.documents.clone();
                let workspace = self.workspace_arg(arguments)?;
                if let Some(query) = query {
                    crate::ast::query(
                        &documents,
                        workspace.descriptor.canonical_root(),
                        &path,
                        query,
                        &captures,
                        max,
                    )
                } else {
                    crate::ast::query_preset(
                        &documents,
                        workspace.descriptor.canonical_root(),
                        &path,
                        preset,
                        &captures,
                        max,
                    )
                }
            }
            "inspect" => {
                require_root(arguments)?;
                let view = arguments
                    .get("view")
                    .and_then(Value::as_str)
                    .unwrap_or("explain");
                let legacy = match view {
                    "tree" => "tree",
                    "ast" => "ast",
                    "compare" => "compare",
                    _ => "explain",
                };
                self.call_tool_inner(legacy, arguments)
            }
            "analyze" => {
                require_root(arguments)?;
                let analysis = arguments
                    .get("analysis")
                    .and_then(Value::as_str)
                    .unwrap_or("affected");
                let legacy = match analysis {
                    "path" => "path",
                    "impact" => "impact",
                    "cycles" => "cycles",
                    "dead_code" => "dead_code",
                    "god_nodes" => "god_nodes",
                    _ => "affected",
                };
                self.call_tool_inner(legacy, arguments)
            }
            "workspace" => {
                let action = arguments
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("status");
                if action == "help" {
                    return Ok(tool_help("overview"));
                }
                if action == "identity" {
                    return self.workspace_identity();
                }
                if action != "list" {
                    require_root(arguments)?;
                }
                let legacy = match action {
                    "list" => "workspaces",
                    "set" => "set_workspace",
                    "use" => "use_workspace",
                    "refresh" => "refresh",
                    "scip_import" => "scip_import",
                    "benchmark" => "benchmark",
                    _ => "status",
                };
                self.call_tool_inner(legacy, arguments)
            }
            "query" => {
                let query = required_str(arguments, "query")?;
                let limit = optional_usize(arguments, "limit", 20)?;
                let token_budget =
                    optional_usize(arguments, "token_budget", DEFAULT_ANSWER_TOKENS)?;
                if arguments.get("roots").is_some()
                    || arguments
                        .get("all_roots")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                {
                    return self.query_many(query, limit, token_budget, arguments);
                }
                let documents = self.documents.clone();
                let answers = self.answers.clone();
                let workspace = self.workspace_arg(arguments)?;
                let root = workspace.descriptor.canonical_root();
                // The answer is a function of the generation it was computed
                // against, so the manifest digest is in the key and a cache hit
                // can only ever describe this exact tree.
                let key = AnswerKey::new(
                    workspace.graph.workspace_id().to_string(),
                    workspace.manifest_digest.clone(),
                    query,
                    limit,
                    token_budget,
                );
                if let Some(cached) = answers.get(&key) {
                    return Ok(cached);
                }
                let answer =
                    workspace
                        .graph
                        .query_budgeted(query, limit, AnswerBudget::new(token_budget));
                let hits = answer
                    .value
                    .iter()
                    .map(|hit| {
                        let mut value = json!(hit);
                        if let Some(context) = crate::context::enrich(&documents, &hit.node, root) {
                            value["context"] = context;
                        }
                        if let Some(ty) = workspace.symbol_types.get(hit.node.id.as_str()) {
                            value["type"] = json!(ty);
                        }
                        value["selector"] =
                            json!(format!("{}#{}", hit.node.path.display(), hit.node.name));
                        value
                    })
                    .collect::<Vec<_>>();
                let value = json!({
                    "workspaceId": workspace.graph.workspace_id().to_string(),
                    "root": root.display().to_string(),
                    "hits": hits,
                    "estimatedTokens": answer.estimated_tokens,
                    "truncated": answer.truncated,
                });
                answers.put(key, value.clone());
                Ok(value)
            }
            "explain" => {
                let node = required_str(arguments, "node")?;
                let limit = optional_usize(arguments, "limit", 50)?;
                let token_budget =
                    optional_usize(arguments, "token_budget", DEFAULT_ANSWER_TOKENS)?;
                let documents = self.documents.clone();
                let workspace = self.workspace_arg(arguments)?;
                let id = resolve_node(&workspace.graph, node)?;
                let answer = workspace
                    .graph
                    .explain_budgeted(&id, limit, AnswerBudget::new(token_budget))
                    .ok_or_else(|| format!("node disappeared: {id}"))?;
                let mut explanation = json!(answer.value);
                if let Some(context) = crate::context::enrich(
                    &documents,
                    &answer.value.node,
                    workspace.descriptor.canonical_root(),
                ) {
                    explanation["context"] = context;
                }
                if let Some(ty) = workspace.symbol_types.get(answer.value.node.id.as_str()) {
                    explanation["type"] = json!(ty);
                }
                Ok(json!({
                    "explanation": explanation,
                    "estimatedTokens": answer.estimated_tokens,
                    "truncated": answer.truncated,
                }))
            }
            "impact" => {
                let mut changed = arguments
                    .get("changed")
                    .and_then(Value::as_array)
                    .map(|values| {
                        values
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                if let Some(diff) = arguments.get("diff").and_then(Value::as_str) {
                    for line in diff.lines() {
                        let path = line
                            .strip_prefix("+++ b/")
                            .or_else(|| line.strip_prefix("--- a/"));
                        if let Some(path) = path
                            && path != "/dev/null"
                        {
                            changed.push(path.to_owned());
                        }
                    }
                }
                changed.sort();
                changed.dedup();
                if changed.is_empty() {
                    return Err("provide changed paths or a unified diff".to_owned());
                }
                let max_depth = optional_usize(arguments, "max_depth", 3)?.clamp(1, 12);
                let max_nodes = optional_usize(arguments, "max_nodes", 200)?.clamp(1, 1000);
                let workspace = self.workspace_arg(arguments)?;
                Ok(crate::diagnostics::impact(
                    &workspace.graph,
                    &changed,
                    max_depth,
                    max_nodes,
                ))
            }
            "cycles" => {
                let max = optional_usize(arguments, "max", 20)?.clamp(1, 100);
                let kinds = parse_kinds(arguments)?.unwrap_or_else(|| {
                    vec![EdgeKind::Calls, EdgeKind::Imports, EdgeKind::ReferencesType]
                });
                let workspace = self.workspace_arg(arguments)?;
                Ok(crate::diagnostics::cycles(&workspace.graph, &kinds, max))
            }
            "dead_code" => {
                let max = optional_usize(arguments, "max", 50)?.clamp(1, 500);
                let workspace = self.workspace_arg(arguments)?;
                Ok(crate::diagnostics::dead_code(&workspace.graph, max))
            }
            "compare" => {
                let left = required_str(arguments, "left")?;
                let right = required_str(arguments, "right")?;
                let documents = self.documents.clone();
                let workspace = self.workspace_arg(arguments)?;
                let left = resolve_node(&workspace.graph, left)?;
                let right = resolve_node(&workspace.graph, right)?;
                let root = workspace.descriptor.canonical_root();
                let side = |id: &NodeId| {
                    let explanation = workspace.graph.explain(id, 512)?;
                    let mut value = json!(explanation.node);
                    if let Some(context) =
                        crate::context::enrich(&documents, &explanation.node, root)
                    {
                        value["context"] = context;
                    }
                    if let Some(ty) = workspace.symbol_types.get(explanation.node.id.as_str()) {
                        value["type"] = json!(ty);
                    }
                    value["incoming"] = json!(explanation.incoming.len());
                    value["outgoing"] = json!(explanation.outgoing.len());
                    Some(value)
                };
                Ok(json!({
                    "left": side(&left).ok_or_else(|| "left node disappeared".to_owned())?,
                    "right": side(&right).ok_or_else(|| "right node disappeared".to_owned())?,
                }))
            }
            "query_ast" => {
                let path = required_str(arguments, "path")?;
                let path = crate::ast::safe_relative(path)
                    .ok_or_else(|| "path must be workspace-relative".to_owned())?;
                let query = required_str(arguments, "query")?;
                let captures = arguments
                    .get("captures")
                    .and_then(Value::as_array)
                    .map(|values| {
                        values
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let max = optional_usize(arguments, "max", 50)?.clamp(1, 500);
                let documents = self.documents.clone();
                let workspace = self.workspace_arg(arguments)?;
                crate::ast::query(
                    &documents,
                    workspace.descriptor.canonical_root(),
                    &path,
                    query,
                    &captures,
                    max,
                )
            }
            "ast" => {
                let path = required_str(arguments, "path")?;
                let path = crate::ast::safe_relative(path)
                    .ok_or_else(|| "path must be workspace-relative".to_owned())?;
                let depth = optional_usize(arguments, "depth", 8)?.min(16);
                let documents = self.documents.clone();
                let workspace = self.workspace_arg(arguments)?;
                crate::ast::parse(
                    &documents,
                    workspace.descriptor.canonical_root(),
                    &path,
                    depth,
                )
            }
            "tree" => {
                let node = required_str(arguments, "node")?;
                let depth = optional_usize(arguments, "depth", 4)?.clamp(1, 8);
                let documents = self.documents.clone();
                let workspace = self.workspace_arg(arguments)?;
                let id = resolve_node(&workspace.graph, node)?;
                let tree = crate::diagnostics::containment_tree(
                    &documents,
                    &workspace.graph,
                    &id,
                    depth,
                    workspace.descriptor.canonical_root(),
                );
                Ok(json!({"tree": tree}))
            }
            "path" => {
                let from = required_str(arguments, "from")?;
                let to = required_str(arguments, "to")?;
                let max_depth = optional_usize(arguments, "max_depth", 8)?;
                let token_budget =
                    optional_usize(arguments, "token_budget", DEFAULT_ANSWER_TOKENS)?;
                let undirected = arguments
                    .get("undirected")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let workspace = self.workspace_arg(arguments)?;
                let from = resolve_node(&workspace.graph, from)?;
                let to = resolve_node(&workspace.graph, to)?;
                Ok(
                    match workspace.graph.path_budgeted(
                        &from,
                        &to,
                        PathOptions {
                            max_depth,
                            undirected,
                        },
                        AnswerBudget::new(token_budget),
                    ) {
                        Some(answer) => json!({
                            "found": true,
                            "path": answer.value,
                            "estimatedTokens": answer.estimated_tokens,
                            "truncated": answer.truncated,
                        }),
                        None => json!({"found": false}),
                    },
                )
            }
            "affected" => {
                let node = required_str(arguments, "node")?;
                let max_depth = optional_usize(arguments, "max_depth", 2)?;
                let token_budget =
                    optional_usize(arguments, "token_budget", DEFAULT_ANSWER_TOKENS)?;
                let kinds = parse_kinds(arguments)?;
                let workspace = self.workspace_arg(arguments)?;
                let id = resolve_node(&workspace.graph, node)?;
                let answer = workspace
                    .graph
                    .affected_budgeted(
                        &id,
                        AffectedOptions { max_depth, kinds },
                        AnswerBudget::new(token_budget),
                    )
                    .ok_or_else(|| format!("node disappeared: {id}"))?;
                Ok(json!({
                    "root": answer.value.root,
                    "nodes": answer.value.nodes,
                    "edges": answer.value.edges,
                    "truncated": answer.truncated,
                    "estimatedTokens": answer.estimated_tokens,
                }))
            }
            "export" => {
                require_root(arguments)?;
                let format = arguments
                    .get("format")
                    .and_then(Value::as_str)
                    .unwrap_or("markdown");
                let title = arguments
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("codel graph");
                let workspace = self.workspace_arg(arguments)?;
                if format == "json" {
                    return Ok(json!({
                        "format": format,
                        "content": workspace.graph.to_json().map_err(|error| error.to_string())?,
                    }));
                }
                let documents = workspace
                    .graph
                    .export(format, title)
                    .ok_or_else(|| format!("unknown export format: {format}"))?;
                if documents.len() == 1 {
                    let document = documents.into_iter().next().expect("one document");
                    Ok(json!({
                        "format": format,
                        "path": document.path,
                        "content": document.content,
                    }))
                } else {
                    Ok(json!({"format": format, "documents": documents}))
                }
            }
            "benchmark" => {
                let workspace = self.workspace_arg(arguments)?;
                Ok(json!({
                    "rawBytes": workspace.raw_bytes,
                    "benchmark": workspace.graph.benchmark(workspace.raw_bytes),
                }))
            }
            "scip_import" => {
                let index = required_str(arguments, "index")?;
                let workspace = self.workspace_arg(arguments)?;
                let root = workspace.descriptor.canonical_root().to_path_buf();
                let index = if std::path::Path::new(index).is_absolute() {
                    std::path::PathBuf::from(index)
                } else {
                    root.join(index)
                };
                let references = codel::load_scip_index(&index, &root)?;
                let external = codel::load_external_symbols(&index)?;
                let external_references = codel::load_external_references(&index, &root)?;
                let marker = root.join(".codel/scip-index");
                if let Some(parent) = marker.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(&marker, index.display().to_string());
                self.scip_index = Some(index.clone());
                self.scoped_graphs.clear();
                Ok(json!({
                    "index": index.display().to_string(),
                    "count": references.len(),
                    "externalSymbolCount": external.len(),
                    "externalSymbols": external,
                    "externalReferenceCount": external_references.len(),
                    "externalReferences": external_references,
                    "references": references,
                    "reload": true,
                }))
            }
            "god_nodes" => {
                let limit = optional_usize(arguments, "limit", 10)?;
                let token_budget =
                    optional_usize(arguments, "token_budget", DEFAULT_ANSWER_TOKENS)?;
                let workspace = self.workspace_arg(arguments)?;
                let answer = workspace
                    .graph
                    .god_nodes_budgeted(limit, AnswerBudget::new(token_budget));
                Ok(json!({
                    "nodes": answer.value,
                    "estimatedTokens": answer.estimated_tokens,
                    "truncated": answer.truncated,
                }))
            }
            "use_workspace" => {
                let root = required_str(arguments, "root")?;
                self.use_workspace(root)
            }
            "workspaces" => self.list_workspaces(),
            "set_workspace" => {
                let root = required_str(arguments, "root")?;
                self.set_workspace(root)
            }
            "refresh" => {
                let active = self.ensure_host()?;
                let root = match arguments
                    .get("root")
                    .or_else(|| arguments.get("workspace"))
                    .and_then(Value::as_str)
                {
                    Some(selector) => canonical_root(selector)?,
                    None => self.resolve_root(&active)?,
                };
                // The cache is keyed on canonical paths, and a host root can
                // arrive as a symlinked spelling. Inserting under the raw
                // spelling would leave the entry the next lookup reads - built
                // before this rebuild - serving the graph this call replaced.
                let root = canonical_key(&root);
                let host = self.host_for_root(&root)?;
                let previous = self.scoped_graphs.get(&root).map(|entry| {
                    (
                        entry
                            .graph
                            .graph
                            .nodes()
                            .map(|node| node.id.clone())
                            .collect::<std::collections::BTreeSet<_>>(),
                        entry.graph.graph.edges().len(),
                    )
                });
                // A refresh is a rebuild: the stored generation is dropped and
                // the sources are parsed again, so the answer reports a real
                // index pass instead of handing back the stored graph.
                let graph = rebuild_workspace(&host, &root)?;
                let digest = graph.manifest_digest.clone();
                self.scoped_graphs.insert(
                    root.clone(),
                    ScopedGraph {
                        graph,
                        digest,
                        checked: Instant::now(),
                    },
                );
                self.dirty.store(false, Ordering::SeqCst);
                let workspace = self
                    .scoped_graphs
                    .get(&root)
                    .map(|entry| &entry.graph)
                    .ok_or_else(|| "refreshed workspace is unavailable".to_owned())?;
                let coverage = workspace.graph.coverage();
                let current = workspace
                    .graph
                    .nodes()
                    .map(|node| node.id.clone())
                    .collect::<std::collections::BTreeSet<_>>();
                let (added, removed, nodes_delta) = if let Some((previous, _)) = &previous {
                    let added = current.difference(previous).count();
                    let removed = previous.difference(&current).count();
                    (
                        added,
                        removed,
                        current.len() as isize - previous.len() as isize,
                    )
                } else {
                    (current.len(), 0, current.len() as isize)
                };
                let edges_delta = previous
                    .as_ref()
                    .map_or(workspace.graph.edges().len() as isize, |(_, edges)| {
                        workspace.graph.edges().len() as isize - *edges as isize
                    });
                Ok(json!({
                    "refreshed": true,
                    "mode": "full",
                    "addedNodes": added,
                    "removedNodes": removed,
                    "nodeDelta": nodes_delta,
                    "edgeDelta": edges_delta,
                    "workspaceId": workspace.graph.workspace_id().to_string(),
                    "root": workspace.descriptor.canonical_root().display().to_string(),
                    "indexStatus": index_status(workspace),
                    "source": workspace.origin(),
                    "patchedFiles": workspace.patched_files,
                    "coverage": coverage,
                    "nodes": workspace.graph.nodes().count(),
                    "edges": workspace.graph.edges().len(),
                    "parsedFiles": workspace.parsed_files,
                    "unsupportedFiles": workspace.unsupported_files,
                    "recoveredFiles": workspace.recovered_files,
                    "failedFiles": workspace.failed_files,
                }))
            }
            "status" => {
                let documents = self.documents.stats();
                let answers = self.answers.stats();
                let workspace = self.workspace_arg(arguments)?;
                let coverage = workspace.graph.coverage();
                Ok(json!({
                    "workspaceId": workspace.graph.workspace_id().to_string(),
                    "root": workspace.descriptor.canonical_root().display().to_string(),
                    "indexStatus": index_status(workspace),
                    "source": workspace.origin(),
                    "patchedFiles": workspace.patched_files,
                    "coverage": coverage,
                    "nodes": workspace.graph.nodes().count(),
                    "edges": workspace.graph.edges().len(),
                    "parsedFiles": workspace.parsed_files,
                    "unsupportedFiles": workspace.unsupported_files,
                    "recoveredFiles": workspace.recovered_files,
                    "failedFiles": workspace.failed_files,
                    // What the caches saved, so a slow call can be read against
                    // the work it repeated instead of the work it did.
                    "documents": {
                        "held": self.documents.len(),
                        "hits": documents.hits,
                        "misses": documents.misses,
                        "queryHits": documents.query_hits,
                        "queryMisses": documents.query_misses,
                    },
                    "answers": {
                        "held": self.answers.len(),
                        "hits": answers.hits,
                        "misses": answers.misses,
                    },
                }))
            }
            other => Err(format!("unknown tool: {other}")),
        }
    }

    fn query_many(
        &mut self,
        query: &str,
        limit: usize,
        token_budget: usize,
        arguments: &Value,
    ) -> Result<Value, String> {
        let mut roots: Vec<String> = if let Some(values) = arguments.get("roots") {
            values
                .as_array()
                .ok_or_else(|| "roots must be an array of paths".to_owned())?
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| "roots entries must be strings".to_owned())
                })
                .collect::<Result<Vec<_>, _>>()?
        } else {
            self.workspaces
                .keys()
                .map(|path| path.display().to_string())
                .collect()
        };
        if roots.is_empty()
            && let Some(root) = self.host.as_ref().and_then(|host| host.root.as_deref())
        {
            roots.push(root.display().to_string());
        }
        let mut seen = BTreeMap::new();
        roots.retain(|root| {
            let key = canonical_key(Path::new(root));
            seen.insert(key, ()).is_none()
        });
        if roots.is_empty() {
            return Err("no workspaces to query".to_owned());
        }

        let per_root_budget = (token_budget / roots.len()).max(1);
        let mut all_hits = Vec::new();
        let mut estimated = 0usize;
        let mut truncated = false;
        let mut summaries = Vec::new();
        for root in &roots {
            let selector = json!({"root": root});
            let workspace = self.workspace_arg(&selector)?;
            let answer =
                workspace
                    .graph
                    .query_budgeted(query, limit, AnswerBudget::new(per_root_budget));
            let workspace_id = workspace.graph.workspace_id().to_string();
            let canonical_root = workspace.descriptor.canonical_root().display().to_string();
            let mut hits = serde_json::to_value(&answer.value)
                .map_err(|error| format!("serialize query hits: {error}"))?;
            if let Some(items) = hits.as_array_mut() {
                for hit in items {
                    hit["root"] = json!(canonical_root);
                    hit["workspaceId"] = json!(workspace_id);
                    all_hits.push(hit.clone());
                }
            }
            estimated += answer.estimated_tokens;
            truncated |= answer.truncated;
            summaries.push(json!({
                "workspaceId": workspace_id,
                "root": canonical_root,
                "hits": answer.value.len(),
                "estimatedTokens": answer.estimated_tokens,
            }));
        }
        if all_hits.len() > limit {
            all_hits.truncate(limit);
            truncated = true;
        }
        Ok(json!({
            "scope": "multi",
            "roots": summaries,
            "hits": all_hits,
            "estimatedTokens": estimated,
            "truncated": truncated,
        }))
    }

    fn workspace_arg(&mut self, arguments: &Value) -> Result<&WorkspaceGraph, String> {
        let Some(selector) = arguments
            .get("root")
            .or_else(|| arguments.get("workspace"))
            .and_then(Value::as_str)
        else {
            return self.workspace();
        };
        if self
            .host
            .as_ref()
            .is_some_and(|host| host.workspace_id.to_string() == selector)
        {
            return self.workspace();
        }
        if let Some((canonical, host)) = self
            .workspaces
            .iter()
            .find(|(_, host)| host.workspace_id.to_string() == selector)
            .map(|(root, host)| (root.clone(), host.clone()))
        {
            self.refresh_scoped_graph(&canonical, &host)?;
            return self
                .scoped_graphs
                .get(&canonical)
                .map(|entry| &entry.graph)
                .ok_or_else(|| "scoped workspace is unavailable".to_owned());
        }
        let canonical = canonical_root(selector)?;
        let active = self
            .host
            .as_ref()
            .and_then(|host| host.root.as_deref())
            .map(canonical_key);
        if std::env::var_os("CODEL_TRACE_CACHE").is_some() {
            eprintln!(
                "codel-trace: arg selector={selector} canonical={} active={:?} scoped={}",
                canonical.display(),
                active.as_ref().map(|path| path.display().to_string()),
                self.scoped_graphs.len()
            );
        }
        if active.as_ref() == Some(&canonical) {
            return self.workspace();
        }
        let host = if let Some(host) = self.workspaces.get(&canonical) {
            host.clone()
        } else {
            let host = implicit_host(&canonical)?;
            self.workspaces.insert(canonical.clone(), host.clone());
            host
        };
        self.refresh_scoped_graph(&canonical, &host)?;
        self.scoped_graphs
            .get(&canonical)
            .map(|entry| &entry.graph)
            .ok_or_else(|| "scoped workspace is unavailable".to_owned())
    }

    /// Serve the graph for one explicit root, rebuilding only when the sources moved.
    ///
    /// The root in a tool call is explicit, so the caller cannot rely on the
    /// active-workspace cache: without this, every call walked the tree,
    /// Host context for a root this call named, or one derived from it.
    fn host_for_root(&mut self, root: &Path) -> Result<HostContext, String> {
        if let Some(host) = self.workspaces.get(root) {
            return Ok(host.clone());
        }
        if let Some(host) = self
            .host
            .as_ref()
            .filter(|host| host.root.as_deref().map(canonical_key) == Some(root.to_path_buf()))
        {
            return Ok(host.clone());
        }
        let host = implicit_host(root)?;
        self.workspaces.insert(root.to_path_buf(), host.clone());
        Ok(host)
    }

    /// Serve one workspace root's graph, rebuilding only when its sources moved.
    ///
    /// The root in a tool call is explicit, so the caller cannot rely on the
    /// active-workspace cache: without this, every call walked the tree,
    /// fingerprinted it by reading every byte, and loaded the graph out of the
    /// store before answering one question. A held graph is served while it is
    /// fresh (inside [`SCOPED_CACHE_TTL`], or while its fingerprint still
    /// matches the tree), and rebuilt otherwise.
    fn refresh_scoped_graph(&mut self, canonical: &Path, host: &HostContext) -> Result<(), String> {
        let dirty = self.dirty.load(Ordering::SeqCst);
        if let Some(entry) = self.scoped_graphs.get(canonical) {
            if !dirty && entry.checked.elapsed() < SCOPED_CACHE_TTL {
                trace_graph("reused (fresh)", canonical);
                return Ok(());
            }
            if !dirty && manifest_digest(host, canonical).is_ok_and(|digest| digest == entry.digest)
            {
                if let Some(entry) = self.scoped_graphs.get_mut(canonical) {
                    entry.checked = Instant::now();
                }
                trace_graph("reused (digest)", canonical);
                return Ok(());
            }
        }
        // A graph already in hand answers an edited tree by patching the files
        // that moved into it, so a reading call pays one walk, one parse of
        // those files and a merge instead of loading the whole stored
        // generation and writing it back. A SCIP index contributes edges a
        // patch cannot regenerate, so a configured one keeps the rebuild.
        if self.scip_index.is_none()
            && let Some(previous) = self.scoped_graphs.get(canonical)
            && let Ok(Some(patched)) = patch_workspace(host, canonical, &previous.graph)
        {
            let digest = patched.manifest_digest.clone();
            self.scoped_graphs.insert(
                canonical.to_path_buf(),
                ScopedGraph {
                    graph: patched,
                    digest,
                    checked: Instant::now(),
                },
            );
            self.dirty.store(false, Ordering::SeqCst);
            trace_graph("patched", canonical);
            return Ok(());
        }
        let graph = load_workspace(host, canonical, self.scip_index.as_deref())?;
        let digest = graph.manifest_digest.clone();
        self.scoped_graphs.insert(
            canonical.to_path_buf(),
            ScopedGraph {
                graph,
                digest,
                checked: Instant::now(),
            },
        );
        // The rebuild just read the tree this watcher flagged, so the flag is
        // satisfied; leaving it set would reload on the next call as well.
        self.dirty.store(false, Ordering::SeqCst);
        trace_graph("loaded", canonical);
        Ok(())
    }

    fn workspace(&mut self) -> Result<&WorkspaceGraph, String> {
        let host = self.ensure_host()?;
        let root = self.resolve_root(&host)?;
        if self.watch_enabled {
            self.start_watcher(&root);
        }
        // The active workspace is one more root with a graph behind it, so it
        // lives in the same cache and answers from it when nothing moved.
        let canonical = canonical_key(&root);
        self.refresh_scoped_graph(&canonical, &host)?;
        self.scoped_graphs
            .get(&canonical)
            .map(|entry| &entry.graph)
            .ok_or_else(|| "workspace is unavailable".to_owned())
    }

    fn set_workspace(&mut self, root: &str) -> Result<Value, String> {
        let canonical = canonical_root(root)?;
        let host = implicit_host(&canonical)?;
        self.workspaces.insert(canonical.clone(), host.clone());
        if !self
            .roots
            .iter()
            .any(|candidate| canonical_key(candidate) == canonical)
        {
            self.roots.push(canonical.clone());
        }
        self.roots_error = None;
        self.activate(host, "tool");
        self.workspace_identity()
    }

    fn use_workspace(&mut self, root: &str) -> Result<Value, String> {
        let canonical = canonical_root(root)?;
        let host = if let Some(host) = self.workspaces.get(&canonical) {
            host.clone()
        } else if self
            .roots
            .iter()
            .any(|candidate| canonical_key(candidate) == canonical)
        {
            let host = implicit_host(&canonical)?;
            self.workspaces.insert(canonical.clone(), host.clone());
            host
        } else {
            return Err(format!(
                "unknown workspace root {}; call set_workspace first",
                canonical.display()
            ));
        };
        self.activate(host, "tool");
        self.workspace_identity()
    }

    fn list_workspaces(&mut self) -> Result<Value, String> {
        if let Some(host) = self.host.clone()
            && let Some(root) = host.root.as_deref()
        {
            self.workspaces.entry(canonical_key(root)).or_insert(host);
        }
        let roots = self.roots.clone();
        for root in roots {
            let key = canonical_key(&root);
            if !self.workspaces.contains_key(&key)
                && let Ok(host) = implicit_host(&key)
            {
                self.workspaces.insert(key, host);
            }
        }
        let active = self
            .host
            .as_ref()
            .and_then(|host| host.root.as_deref())
            .map(|root| canonical_key(root).display().to_string());
        let active_workspace_id = self.host.as_ref().map(|host| host.workspace_id.to_string());
        let workspaces: Vec<Value> = self
            .workspaces
            .iter()
            .map(|(root, host)| {
                json!({
                    "workspaceId": host.workspace_id.to_string(),
                    "label": root
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or_else(|| root.to_str().unwrap_or("workspace")),
                    "root": root.display().to_string(),
                    "storeRoot": host.store_root.as_ref().map(|path| path.display().to_string()),
                    "active": active.as_deref() == Some(root.to_string_lossy().as_ref()),
                })
            })
            .collect();
        Ok(json!({
            "active": active,
            "activeWorkspaceId": active_workspace_id,
            "workspaces": workspaces,
        }))
    }

    fn activate(&mut self, host: HostContext, source: &'static str) {
        let root = host.root.clone();
        let previous = self
            .host
            .as_ref()
            .and_then(|host| host.root.as_deref())
            .map(canonical_key);
        let next = root.as_deref().map(canonical_key);
        self.host = Some(host);
        self.host_explicit = true;
        self.identity_source = source;
        // The graphs stay. Each is keyed by its canonical root and revalidated
        // against the manifest digest before it answers, so switching workspaces
        // keeps the one just left warm instead of rebuilding it on the way back;
        // only the watch, which follows one root, has to move.
        if self.watch_enabled && previous != next {
            self.watcher = None;
            if let Some(root) = root {
                self.start_watcher(&root);
            }
        }
    }

    fn workspace_identity(&mut self) -> Result<Value, String> {
        let explicit = self.host_explicit;
        let host = self.ensure_host()?;
        let root = self.resolve_root(&host)?;
        let root_source = if self.identity_source == "tool" {
            "tool"
        } else if explicit {
            "host"
        } else if std::env::var_os("CODEL_ROOT").is_some() {
            "env"
        } else if self.roots.is_empty() {
            "cwd"
        } else {
            "mcp-roots"
        };
        Ok(json!({
            "workspaceId": host.workspace_id.to_string(),
            "label": root
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_else(|| root.to_str().unwrap_or("workspace")),
            "root": root.display().to_string(),
            "storeRoot": host.store_root.as_ref().map(|path| path.display().to_string()),
            "source": self.identity_source,
            "rootSource": root_source,
        }))
    }

    fn ensure_host(&mut self) -> Result<HostContext, String> {
        if let Some(host) = &self.host {
            return Ok(host.clone());
        }
        let root = if let Some(root) = std::env::var_os("CODEL_ROOT") {
            PathBuf::from(root)
        } else {
            match self.roots.as_slice() {
                [] => {
                    let cwd = std::env::current_dir()
                        .map_err(|error| format!("cannot determine workspace root: {error}"))?;
                    eprintln!(
                        "codel-mcp: no host root or MCP roots; using process cwd {} (set CODEL_ROOT or send MCP roots)",
                        cwd.display()
                    );
                    cwd
                }
                [root, ..] => root.clone(),
            }
        };
        let host = implicit_host(&root)?;
        self.host = Some(host.clone());
        Ok(host)
    }

    fn resolve_root(&self, host: &HostContext) -> Result<PathBuf, String> {
        if let Some(root) = &host.root {
            if !self.roots.is_empty() {
                let canonical = std::fs::canonicalize(root)
                    .map_err(|error| format!("host root is not readable: {error}"))?;
                let listed = self.roots.iter().any(|candidate| {
                    std::fs::canonicalize(candidate).is_ok_and(|path| path == canonical)
                });
                if !listed {
                    return Err("host root is not among the MCP roots".to_owned());
                }
            }
            return Ok(root.clone());
        }
        if let Some(root) = std::env::var_os("CODEL_ROOT") {
            return Ok(PathBuf::from(root));
        }
        match self.roots.as_slice() {
            [] => Err(match &self.roots_error {
                Some(error) => format!("no workspace root; MCP roots failed: {error}"),
                None => "no workspace root; supply host context root, CODEL_ROOT, or MCP roots"
                    .to_owned(),
            }),
            [root] => Ok(root.clone()),
            _ => Err("multiple MCP roots; host context must select one".to_owned()),
        }
    }
}

/// Build a host context when the client did not send one.
///
/// The workspace id lives inside the worktree at .codel/workspace-id. It is
/// generated once, then reused across restarts. This keeps distinct worktrees
/// isolated without deriving identity from a path alone. An explicit host
/// context always wins.
fn canonical_root(root: &str) -> Result<PathBuf, String> {
    let canonical = std::fs::canonicalize(root)
        .map_err(|error| format!("workspace root is not readable: {error}"))?;
    if !canonical.is_dir() {
        return Err(format!(
            "workspace root is not a directory: {}",
            canonical.display()
        ));
    }
    Ok(canonical)
}

fn canonical_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Report why a scoped graph was served or rebuilt under `CODEL_TRACE_CACHE`.
///
/// A warm call should say "reused"; a "loaded" after a workspace switch means
/// the graph cache dropped the workspace that was just left.
fn trace_graph(reason: &str, canonical: &Path) {
    if std::env::var_os("CODEL_TRACE_CACHE").is_some() {
        eprintln!("codel-trace: graph {reason} {}", canonical.display());
    }
}

/// Whether a watched path is a change the graph could see.
///
/// The watcher covers the whole worktree, so it also reports codel's own store
/// and every scratch directory a build writes. Counting those would drop the
/// cached graph after the server's own index write and rebuild it on the next
/// call, which is exactly the cost the cache exists to avoid.
fn is_source_change(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .all(|component| {
            let name = component.as_os_str().to_string_lossy();
            !(name.starts_with('.') || name == "node_modules" || name == "target")
        })
}

/// Host context for a root named by a caller rather than by the host process.
///
/// Uses the worktree's own workspace marker and store, so every entry point -
/// server, refresh, watch - reads and writes the same generation.
pub fn implicit_host(root: &Path) -> Result<HostContext, String> {
    let workspace_id = implicit_workspace_id(root)?;
    let store_root = std::env::var_os("CODEL_STORE_ROOT")
        .map(PathBuf::from)
        .or_else(|| Some(root.join(".codel").join("store")));
    Ok(HostContext {
        workspace_id,
        root: Some(root.to_path_buf()),
        store_root,
    })
}

fn implicit_workspace_id(root: &Path) -> Result<WorkspaceId, String> {
    let marker = root.join(".codel").join("workspace-id");
    // The marker and the store are codel's own state inside the worktree: the
    // folder keeps its own ignore file so a reader's `git status` never lists
    // them. This runs on every open, so a worktree indexed before the rule
    // existed picks it up.
    if let Some(directory) = marker.parent() {
        let _ = codel::store::keep_untracked(directory);
    }
    if let Ok(text) = std::fs::read_to_string(&marker) {
        return text
            .trim()
            .parse()
            .map_err(|error| format!("invalid {}: {error}", marker.display()));
    }
    let workspace_id = WorkspaceId::new();
    let _ = std::fs::write(&marker, workspace_id.to_string());
    Ok(workspace_id)
}

fn required_str<'a>(arguments: &'a Value, key: &str) -> Result<&'a str, String> {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing string argument '{key}'"))
}

fn is_public_tool(name: &str) -> bool {
    matches!(
        name,
        "help" | "search" | "ast_query" | "inspect" | "analyze" | "workspace" | "export"
    )
}

fn require_root(arguments: &Value) -> Result<&str, String> {
    arguments
        .get("root")
        .and_then(Value::as_str)
        .filter(|root| !root.is_empty())
        .ok_or_else(|| "missing required absolute workspace root 'root'".to_owned())
}

fn optional_usize(arguments: &Value, key: &str, default: usize) -> Result<usize, String> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_u64()
            .map(|value| value.min(usize::MAX as u64) as usize)
            .ok_or_else(|| format!("argument '{key}' must be a non-negative integer")),
    }
}

fn tool_help(topic: &str) -> Value {
    json!({
        "tool": "help",
        "topic": topic,
        "start": "Call help first. Then follow: search -> inspect -> analyze.",
        "workspace": {
            "rule": "ALWAYS pass the absolute workspace root as root. Every response echoes workspace {workspaceId,label,root}.",
            "discover": {"name": "workspace", "arguments": {"action": "list"}},
            "select": "Use the root path from action=list. Only list/help/identity may omit root."
        },
        "nodes": {
            "rule": "Inspect/analyze accept a node id from search, or path#name when names are ambiguous."
        },
        "tools": [
            {"name": "help", "use": "Read this usage flow."},
            {"name": "search", "use": "Find declarations by name or path words."},
            {"name": "ast_query", "use": "Language-aware preset (functions/classes/methods/calls/imports), or a custom Tree-sitter query."},
            {"name": "inspect", "use": "view=explain|tree|ast|compare for one node."},
            {"name": "analyze", "use": "analysis=affected|path|impact|cycles|dead_code|god_nodes."},
            {"name": "workspace", "use": "action=list|status|set|use|refresh|scip_import|benchmark."},
            {"name": "export", "use": "Export the graph."}
        ],
        "workflows": [
            {
                "goal": "Find a function or file",
                "call": {"name": "search", "arguments": {"query": "quick_sort", "root": "/abs/workspace"}}
            },
            {
                "goal": "See how a symbol is implemented and used",
                "call": {"name": "inspect", "arguments": {"view": "explain", "node": "quick_sort", "root": "/abs/workspace"}}
            },
            {
                "goal": "See containment/tree structure",
                "call": {"name": "inspect", "arguments": {"view": "tree", "node": "quick_sort", "depth": 3, "root": "/abs/workspace"}}
            },
            {
                "goal": "Find a structural pattern",
                "call": {"name": "ast_query", "arguments": {"path": "quicksort/quicksort.py", "preset": "functions", "root": "/abs/workspace"}}
            },
            {
                "goal": "Find callers/dependents",
                "call": {"name": "analyze", "arguments": {"analysis": "affected", "node": "quick_sort", "root": "/abs/workspace"}}
            },
            {
                "goal": "Assess impact of changed files",
                "call": {"name": "analyze", "arguments": {"analysis": "impact", "changed": ["src/sort.rs"], "root": "/abs/workspace"}}
            },
            {
                "goal": "Find cycles or dead code",
                "call": {"name": "analyze", "arguments": {"analysis": "cycles", "root": "/abs/workspace"}}
            },
            {
                "goal": "Refresh after edits",
                "call": {"name": "workspace", "arguments": {"action": "refresh", "root": "/abs/workspace"}}
            },
            {
                "goal": "Import SCIP",
                "call": {"name": "workspace", "arguments": {"action": "scip_import", "index": "index.scip", "root": "/abs/workspace"}}
            },
            {
                "goal": "Inspect another workspace",
                "call": {"name": "workspace", "arguments": {"action": "list"}}
            }
        ]
    })
}

fn parse_kinds(arguments: &Value) -> Result<Option<Vec<EdgeKind>>, String> {
    let Some(value) = arguments.get("kinds") else {
        return Ok(None);
    };
    let array = value
        .as_array()
        .ok_or_else(|| "argument 'kinds' must be an array".to_owned())?;
    let mut kinds = Vec::with_capacity(array.len());
    for item in array {
        let name = item
            .as_str()
            .ok_or_else(|| "every kind must be a string".to_owned())?;
        kinds.push(match name {
            "contains" => EdgeKind::Contains,
            "calls" => EdgeKind::Calls,
            "imports" => EdgeKind::Imports,
            "inherits" => EdgeKind::Inherits,
            "implements" => EdgeKind::Implements,
            "references_type" => EdgeKind::ReferencesType,
            "accesses" => EdgeKind::Accesses,
            "writes" => EdgeKind::Writes,
            "scip" => EdgeKind::Scip,
            other => return Err(format!("unknown edge kind: {other}")),
        });
    }
    Ok(Some(kinds))
}

fn resolve_node(graph: &CodeGraph, value: &str) -> Result<NodeId, String> {
    if let Some(node) = graph.nodes().find(|node| node.id.as_str() == value) {
        return Ok(node.id.clone());
    }

    // Accept a byte-range symbol id whose ":kind" suffix was omitted.
    if value.starts_with("symbol:") {
        let prefix = format!("{value}:");
        let matches = graph
            .nodes()
            .filter(|node| node.id.as_str().starts_with(&prefix))
            .collect::<Vec<_>>();
        match matches.as_slice() {
            [node] => return Ok(node.id.clone()),
            [] => {}
            _ => return Err(ambiguous(value, &matches)),
        }
    }

    let (path_filter, name) = value
        .rsplit_once('#')
        .map_or((None, value), |(path, name)| (Some(path), name));
    let exact = graph
        .nodes()
        .filter(|node| node.name == name && path_matches(node, path_filter))
        .collect::<Vec<_>>();
    match exact.as_slice() {
        [node] => return Ok(node.id.clone()),
        [] => {}
        _ => return Err(ambiguous(value, &exact)),
    }

    let hits = graph
        .query(name, 100)
        .into_iter()
        .filter(|hit| path_matches(&hit.node, path_filter))
        .map(|hit| hit.node)
        .collect::<Vec<_>>();
    match hits.as_slice() {
        [] => Err(format!(
            "no node matches '{value}'; use search to get a node id, or path#name (e.g. quicksort/quicksort.py#quick_sort)"
        )),
        [node] => Ok(node.id.clone()),
        _ => Err(ambiguous(value, &hits.iter().collect::<Vec<_>>())),
    }
}

fn path_matches(node: &codel::graph::GraphNode, filter: Option<&str>) -> bool {
    let Some(filter) = filter else {
        return true;
    };
    let path = node.path.to_string_lossy().replace('\\', "/");
    let filter = filter.replace('\\', "/");
    path == filter || path.ends_with(&filter) || filter.ends_with(&path) || path.contains(&filter)
}

fn ambiguous(value: &str, nodes: &[&codel::graph::GraphNode]) -> String {
    format!(
        "'{value}' is ambiguous: {}; use one of those ids, or path#name (e.g. quicksort/quicksort.py#quick_sort)",
        nodes
            .iter()
            .take(8)
            .map(|node| format!("{} ({})", node.name, node.id))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn status_label(status: Option<SourceIndexStatus>) -> &'static str {
    match status {
        None => "store",
        Some(SourceIndexStatus::Complete) => "complete",
        Some(SourceIndexStatus::Partial) => "partial",
        Some(SourceIndexStatus::Cancelled) => "cancelled",
        Some(SourceIndexStatus::Failed) => "failed",
    }
}

/// Index state of a served workspace, naming an incremental pass as such.
fn index_status(workspace: &WorkspaceGraph) -> &'static str {
    if workspace.patched_files.is_some() {
        "incremental"
    } else {
        status_label(workspace.status)
    }
}

fn tool_result(value: Value, is_error: bool) -> Value {
    let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_owned());
    json!({
        "content": [{"type": "text", "text": text}],
        "isError": is_error,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use codel::WorkspaceId;
    use serde_json::json;
    use tempfile::tempdir;

    fn last_value(server: &McpServer<Vec<u8>>) -> Value {
        let text = String::from_utf8_lossy(&server.writer);
        let line = text.lines().last().expect("a response line");
        serde_json::from_str(line).expect("valid response JSON")
    }

    fn initialize(
        server: &mut McpServer<Vec<u8>>,
        workspace_id: Option<&str>,
        root: Option<&str>,
        store_root: Option<&str>,
    ) {
        let mut meta = json!({});
        if let Some(workspace_id) = workspace_id {
            meta["workspaceId"] = json!(workspace_id);
        }
        if let Some(root) = root {
            meta["root"] = json!(root);
        }
        if let Some(store_root) = store_root {
            meta["storeRoot"] = json!(store_root);
        }
        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "_meta": {"codel": meta},
                },
            }))
            .expect("initialize");
        server
            .handle(json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized",
            }))
            .expect("initialized");
    }

    fn tool_text(response: &Value) -> Value {
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .expect("tool text");
        serde_json::from_str(text).expect("tool JSON")
    }

    #[test]
    fn initialize_and_list_tools() {
        let mut server = McpServer::new(Vec::new());
        initialize(&mut server, None, None, None);
        let response = last_value(&server);
        assert_eq!(response["result"]["protocolVersion"], PROTOCOL_VERSION);
        assert!(
            response["result"]["instructions"]
                .as_str()
                .is_some_and(|text| text.contains("help")),
            "{response}"
        );

        server
            .handle(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
            .expect("tools/list");
        let response = last_value(&server);
        let names: Vec<&str> = response["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .map(|tool| tool["name"].as_str().expect("tool name"))
            .collect();
        assert_eq!(names.len(), 7);
        assert!(names.contains(&"help"));
        assert!(names.contains(&"ast_query"));
        assert!(names.contains(&"search"));
        assert!(names.contains(&"inspect"));
        assert!(names.contains(&"analyze"));
        assert!(names.contains(&"workspace"));
        assert!(names.contains(&"export"));
    }

    #[test]
    fn indexes_a_workspace_and_answers_graph_queries() {
        let directory = tempdir().expect("temp dir");
        fs::create_dir_all(directory.path().join("src")).expect("src dir");
        fs::write(
            directory.path().join("src/lib.rs"),
            b"fn alpha() { beta(); }\nfn beta() {}\n",
        )
        .expect("source");
        let workspace_id = WorkspaceId::new();
        let mut server = McpServer::new(Vec::new());
        initialize(
            &mut server,
            Some(&workspace_id.to_string()),
            Some(&directory.path().display().to_string()),
            None,
        );

        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "query", "arguments": {"query": "beta"}},
            }))
            .expect("query");
        let query = tool_text(&last_value(&server));
        assert_eq!(query["workspaceId"], workspace_id.to_string());
        assert_eq!(query["hits"][0]["node"]["name"], "beta");
        assert!(
            query["hits"][0]["context"]["snippet"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("fn beta")),
            "{query}"
        );

        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "affected", "arguments": {"node": "beta"}},
            }))
            .expect("affected");
        let affected = tool_text(&last_value(&server));
        assert!(
            affected["nodes"]
                .as_array()
                .expect("nodes")
                .iter()
                .any(|node| node["node"]["name"] == "alpha" && node["depth"] == 1)
        );

        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "tree",
                    "arguments": {"node": "alpha", "depth": 2}
                },
            }))
            .expect("tree");
        let tree = tool_text(&last_value(&server));
        assert_eq!(tree["tree"]["name"], "alpha", "{tree}");
        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "ast",
                    "arguments": {"path": "src/lib.rs", "depth": 3}
                },
            }))
            .expect("ast");
        let ast = tool_text(&last_value(&server));
        assert!(
            ast["sexp"]
                .as_str()
                .is_some_and(|sexp| sexp.contains("function_item")),
            "{ast}"
        );
        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "compare",
                    "arguments": {"left": "alpha", "right": "beta"}
                },
            }))
            .expect("compare");
        let compare = tool_text(&last_value(&server));
        assert_eq!(compare["left"]["name"], "alpha");
        assert_eq!(compare["right"]["name"], "beta");

        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": {
                    "name": "query_ast",
                    "arguments": {
                        "path": "src/lib.rs",
                        "query": "(function_item name: (identifier) @name)"
                    }
                },
            }))
            .expect("ast query");
        let ast_query = tool_text(&last_value(&server));
        assert!(
            ast_query["matches"]
                .as_array()
                .is_some_and(|matches| !matches.is_empty()),
            "{ast_query}"
        );
        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": {"name": "cycles", "arguments": {}},
            }))
            .expect("cycles");
        assert_eq!(tool_text(&last_value(&server))["count"], 0);
        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {"name": "dead_code", "arguments": {}},
            }))
            .expect("dead code");
        let dead = tool_text(&last_value(&server));
        assert!(
            dead["candidates"]
                .as_array()
                .is_some_and(|candidates| candidates.iter().any(|node| node["name"] == "alpha")),
            "{dead}"
        );
        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {
                    "name": "impact",
                    "arguments": {"changed": ["src/lib.rs"]}
                },
            }))
            .expect("impact");
        let impact = tool_text(&last_value(&server));
        assert!(
            impact["changedNodes"]
                .as_array()
                .is_some_and(|nodes| !nodes.is_empty()),
            "{impact}"
        );

        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {"name": "path", "arguments": {"from": "alpha", "to": "beta"}},
            }))
            .expect("path");
        let path = tool_text(&last_value(&server));
        assert_eq!(path["found"], true);
        assert_eq!(path["path"]["edges"][0]["class"], "inferred");

        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {"name": "status", "arguments": {}},
            }))
            .expect("status");
        let status = tool_text(&last_value(&server));
        assert_eq!(status["workspaceId"], workspace_id.to_string());
        assert!(status["nodes"].as_u64().unwrap_or(0) >= 2);
    }

    #[test]
    fn unknown_tools_return_a_tool_error() {
        let mut server = McpServer::new(Vec::new());
        initialize(&mut server, None, None, None);
        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "nope", "arguments": {}},
            }))
            .expect("unknown tool");
        let response = last_value(&server);
        assert_eq!(response["result"]["isError"], true);
    }
    #[test]
    fn loads_graph_from_store_after_restart() {
        let directory = tempdir().expect("temp dir");
        fs::create_dir_all(directory.path().join("src")).expect("src dir");
        fs::write(
            directory.path().join("src/lib.rs"),
            b"fn alpha() { beta(); }
fn beta() {}
",
        )
        .expect("source");
        let workspace_id = WorkspaceId::new();
        let store_directory = tempdir().expect("store dir");
        let store_text = store_directory.path().display().to_string();
        let root_text = directory.path().display().to_string();

        let mut first = McpServer::new(Vec::new());
        initialize(
            &mut first,
            Some(&workspace_id.to_string()),
            Some(&root_text),
            Some(&store_text),
        );
        first
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "query", "arguments": {"query": "beta"}},
            }))
            .expect("first query");
        let query = tool_text(&last_value(&first));
        assert_eq!(query["hits"][0]["node"]["name"], "beta");

        let mut second = McpServer::new(Vec::new());
        initialize(
            &mut second,
            Some(&workspace_id.to_string()),
            Some(&root_text),
            Some(&store_text),
        );

        second
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "status", "arguments": {}},
            }))
            .expect("status");
        let status = tool_text(&last_value(&second));
        assert_eq!(status["source"], "store");

        second
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "query", "arguments": {"query": "gamma"}},
            }))
            .expect("query");
        let query = tool_text(&last_value(&second));
        assert_eq!(query["hits"].as_array().expect("hits").len(), 0);

        fs::write(directory.path().join("src/extra.rs"), b"fn gamma() {}\n").expect("new source");
        let mut third = McpServer::new(Vec::new());
        initialize(
            &mut third,
            Some(&workspace_id.to_string()),
            Some(&root_text),
            Some(&store_text),
        );
        third
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {"name": "status", "arguments": {}},
            }))
            .expect("refresh status");
        let status = tool_text(&last_value(&third));
        assert_eq!(status["source"], "index");
        third
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {"name": "query", "arguments": {"query": "gamma"}},
            }))
            .expect("refresh query");
        let query = tool_text(&last_value(&third));
        assert!(
            query["hits"]
                .as_array()
                .expect("hits")
                .iter()
                .any(|hit| hit["node"]["name"] == "gamma")
        );
    }

    #[test]
    fn indexes_typescript_workspace() {
        let directory = tempdir().expect("temp dir");
        fs::create_dir_all(directory.path().join("src")).expect("src dir");
        fs::write(
            directory.path().join("src/app.ts"),
            b"class Service { run() { helper(); } }
function helper() {}
",
        )
        .expect("source");
        let workspace_id = WorkspaceId::new();
        let mut server = McpServer::new(Vec::new());
        initialize(
            &mut server,
            Some(&workspace_id.to_string()),
            Some(&directory.path().display().to_string()),
            None,
        );

        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "query", "arguments": {"query": "helper"}},
            }))
            .expect("query");
        let query = tool_text(&last_value(&server));
        assert!(
            query["hits"]
                .as_array()
                .expect("hits")
                .iter()
                .any(|hit| hit["node"]["name"] == "helper")
        );

        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "affected", "arguments": {"node": "helper"}},
            }))
            .expect("affected");
        let affected = tool_text(&last_value(&server));
        assert!(
            affected["nodes"]
                .as_array()
                .expect("nodes")
                .iter()
                .any(|node| node["node"]["name"] == "run")
        );
    }
    #[test]
    fn type_references_create_graph_edges() {
        let directory = tempdir().expect("temp dir");
        fs::create_dir_all(directory.path().join("src")).expect("src dir");
        fs::write(
            directory.path().join("src/app.ts"),
            b"class Bar {}
class Foo { value: Bar; }
",
        )
        .expect("source");
        let workspace_id = WorkspaceId::new();
        let mut server = McpServer::new(Vec::new());
        initialize(
            &mut server,
            Some(&workspace_id.to_string()),
            Some(&directory.path().display().to_string()),
            None,
        );

        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "affected", "arguments": {"node": "Bar", "kinds": ["references_type", "contains"]}},
            }))
            .expect("affected");
        let affected = tool_text(&last_value(&server));
        assert!(
            affected["nodes"]
                .as_array()
                .expect("nodes")
                .iter()
                .any(|node| node["node"]["name"] == "value"),
            "affected: {affected}"
        );
    }

    #[test]
    fn indexes_python_workspace() {
        let directory = tempdir().expect("temp dir");
        fs::create_dir_all(directory.path().join("src")).expect("src dir");
        fs::write(
            directory.path().join("src/app.py"),
            b"class Base:
    pass
class Child(Base):
    def run(self):
        helper()
def helper():
    pass
",
        )
        .expect("source");
        let workspace_id = WorkspaceId::new();
        let mut server = McpServer::new(Vec::new());
        initialize(
            &mut server,
            Some(&workspace_id.to_string()),
            Some(&directory.path().display().to_string()),
            None,
        );

        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "query", "arguments": {"query": "helper"}},
            }))
            .expect("query");
        let query = tool_text(&last_value(&server));
        assert!(
            query["hits"]
                .as_array()
                .expect("hits")
                .iter()
                .any(|hit| hit["node"]["name"] == "helper")
        );

        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "affected", "arguments": {"node": "Base"}},
            }))
            .expect("affected");
        let affected = tool_text(&last_value(&server));
        assert!(
            affected["nodes"]
                .as_array()
                .expect("nodes")
                .iter()
                .any(|node| node["node"]["name"] == "Child")
        );
    }

    #[test]
    fn exports_reports_and_benchmarks_the_graph() {
        let directory = tempdir().expect("temp dir");
        fs::create_dir_all(directory.path().join("src")).expect("src dir");
        fs::write(
            directory.path().join("src/lib.rs"),
            b"fn alpha() { beta(); }
fn beta() {}
",
        )
        .expect("source");
        let workspace_id = WorkspaceId::new();
        let mut server = McpServer::new(Vec::new());
        initialize(
            &mut server,
            Some(&workspace_id.to_string()),
            Some(&directory.path().display().to_string()),
            None,
        );

        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "export", "arguments": {"format": "markdown", "root": directory.path().display().to_string()}},
            }))
            .expect("export");
        let export = tool_text(&last_value(&server));
        assert!(
            export["content"]
                .as_str()
                .unwrap_or_default()
                .contains("God nodes")
        );

        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "benchmark", "arguments": {}},
            }))
            .expect("benchmark");
        let benchmark = tool_text(&last_value(&server));
        assert!(benchmark["rawBytes"].as_u64().unwrap_or(0) > 0);
        assert!(benchmark["benchmark"]["graphBytes"].as_u64().unwrap_or(0) > 0);
    }
    #[test]
    fn implicit_host_reuses_the_worktree_marker() {
        let directory = tempfile::tempdir().expect("tempdir");
        let first = implicit_host(directory.path()).expect("first host");
        let second = implicit_host(directory.path()).expect("second host");
        assert_eq!(first.workspace_id, second.workspace_id);
        assert!(first.root.as_deref() == Some(directory.path()));
        assert_eq!(
            first.store_root.as_deref(),
            Some(directory.path().join(".codel").join("store").as_path())
        );
        assert!(
            directory
                .path()
                .join(".codel")
                .join("workspace-id")
                .is_file()
        );
    }
    #[test]
    fn set_workspace_switches_root_and_creates_marker() {
        let directory = tempfile::tempdir().expect("tempdir");
        let mut server = McpServer::new(Vec::new());
        server.disable_roots();
        let root = directory.path().to_str().expect("utf8");
        let value = server.set_workspace(root).expect("switch");
        assert_eq!(value["source"], "tool");
        assert_eq!(value["rootSource"], "tool");
        assert_eq!(
            value["root"].as_str(),
            Some(
                std::fs::canonicalize(directory.path())
                    .expect("canonical")
                    .to_str()
                    .expect("utf8")
            )
        );
        assert!(
            directory
                .path()
                .join(".codel")
                .join("workspace-id")
                .is_file()
        );
    }
    #[test]
    fn keeps_multiple_workspaces_and_switches_between_them() {
        let first = tempfile::tempdir().expect("first");
        let second = tempfile::tempdir().expect("second");
        let mut server = McpServer::new(Vec::new());
        server.disable_roots();
        let one = server
            .set_workspace(first.path().to_str().expect("utf8"))
            .expect("first workspace");
        let two = server
            .set_workspace(second.path().to_str().expect("utf8"))
            .expect("second workspace");
        assert_ne!(one["workspaceId"], two["workspaceId"]);

        let listed = server.list_workspaces().expect("list");
        assert_eq!(listed["workspaces"].as_array().expect("array").len(), 2);
        assert_eq!(listed["active"], two["root"]);

        let switched = server
            .use_workspace(first.path().to_str().expect("utf8"))
            .expect("switch back");
        assert_eq!(switched["workspaceId"], one["workspaceId"]);
        assert_eq!(switched["source"], "tool");
    }
    #[test]
    fn query_root_argument_is_isolated_from_the_active_workspace() {
        let first = tempfile::tempdir().expect("first");
        let second = tempfile::tempdir().expect("second");
        std::fs::write(
            first.path().join("alpha.rs"),
            "fn alpha() {}
",
        )
        .expect("alpha");
        std::fs::write(
            second.path().join("beta.rs"),
            "fn beta() {}
",
        )
        .expect("beta");
        let mut server = McpServer::new(Vec::new());
        server.disable_roots();
        let first_root = first.path().to_str().expect("utf8");
        let second_root = second.path().to_str().expect("utf8");
        server.set_workspace(second_root).expect("active");

        let alpha = server
            .call_tool("query", &json!({"query": "alpha", "root": first_root}))
            .expect("alpha query");
        assert!(
            alpha["hits"]
                .as_array()
                .expect("hits")
                .iter()
                .any(|hit| hit["node"]["name"] == "alpha")
        );
        let beta = server
            .call_tool("query", &json!({"query": "beta"}))
            .expect("beta query");
        assert!(
            beta["hits"]
                .as_array()
                .expect("hits")
                .iter()
                .any(|hit| hit["node"]["name"] == "beta")
        );
    }
    #[test]
    fn multi_root_query_tags_each_hit_with_its_workspace() {
        let first = tempfile::tempdir().expect("first");
        let second = tempfile::tempdir().expect("second");
        std::fs::write(
            first.path().join("alpha.rs"),
            "fn alpha() {}
",
        )
        .expect("alpha");
        std::fs::write(
            second.path().join("beta.rs"),
            "fn alpha() {}
fn beta() {}
",
        )
        .expect("beta");
        let mut server = McpServer::new(Vec::new());
        server.disable_roots();
        let first_root = first.path().to_str().expect("utf8");
        let second_root = second.path().to_str().expect("utf8");
        server.set_workspace(first_root).expect("first");
        server.set_workspace(second_root).expect("second");

        let result = server
            .call_tool(
                "query",
                &json!({
                    "query": "alpha",
                    "roots": [first_root, second_root],
                    "limit": 10
                }),
            )
            .expect("multi query");
        assert_eq!(result["scope"], "multi");
        let hits = result["hits"].as_array().expect("hits");
        assert!(hits.len() >= 2);
        let first_canonical = std::fs::canonicalize(first_root).expect("canonical");
        let second_canonical = std::fs::canonicalize(second_root).expect("canonical");
        assert!(
            hits.iter()
                .any(|hit| hit["root"] == first_canonical.to_str().expect("utf8"))
        );
        assert!(
            hits.iter()
                .any(|hit| hit["root"] == second_canonical.to_str().expect("utf8"))
        );
        assert!(hits.iter().all(|hit| hit["workspaceId"].is_string()));
    }
    #[test]
    fn scip_import_adds_graph_edges_end_to_end() {
        use scip::types::{Document, Index, Occurrence, SingleLineRange, SymbolRole};

        let directory = tempdir().expect("temp dir");
        fs::create_dir_all(directory.path().join("src")).expect("src dir");
        let source = "class A { /** doc */ int value; int run() { return value; } }
";
        fs::write(directory.path().join("src/A.java"), source).expect("source");
        let definition_start = source.find("value").expect("definition");
        let reference_start = source.rfind("value").expect("reference");

        let mut definition = Occurrence::new();
        definition.symbol = "scip java . . value".to_owned();
        definition.symbol_roles = SymbolRole::Definition as i32;
        let mut range = SingleLineRange::new();
        range.line = 0;
        range.start_character = definition_start as i32;
        range.end_character = (definition_start + 5) as i32;
        definition.set_single_line_range(range);

        let mut reference = Occurrence::new();
        reference.symbol = definition.symbol.clone();
        reference.symbol_roles = SymbolRole::ReadAccess as i32;
        let mut range = SingleLineRange::new();
        range.line = 0;
        range.start_character = reference_start as i32;
        range.end_character = (reference_start + 5) as i32;
        reference.set_single_line_range(range);

        let mut document = Document::new();
        document.relative_path = "src/A.java".to_owned();
        document.text = source.to_owned();
        document.occurrences = vec![definition, reference];
        let mut index = Index::new();
        index.documents.push(document);
        let index_path = directory.path().join("index.scip");
        scip::write_message_to_file(&index_path, index).expect("index");

        let workspace_id = WorkspaceId::new();
        let store = tempdir().expect("store");
        let store_root = store.path().display().to_string();
        let mut server = McpServer::new(Vec::new());
        initialize(
            &mut server,
            Some(&workspace_id.to_string()),
            Some(&directory.path().display().to_string()),
            Some(&store_root),
        );
        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "scip_import",
                    "arguments": {"index": index_path.display().to_string()}
                },
            }))
            .expect("import");
        assert_eq!(tool_text(&last_value(&server))["count"], 1);

        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "affected",
                    "arguments": {"node": "value", "kinds": ["accesses"]}
                },
            }))
            .expect("affected");
        let affected = tool_text(&last_value(&server));
        assert!(
            affected["nodes"]
                .as_array()
                .expect("nodes")
                .iter()
                .any(|node| node["node"]["name"] == "run"),
            "{affected}"
        );

        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "explain",
                    "arguments": {"node": "value"}
                },
            }))
            .expect("explain");
        let explanation = tool_text(&last_value(&server));
        assert!(
            explanation["explanation"]["context"]["snippet"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("int value")),
            "{explanation}"
        );
        assert!(
            explanation["explanation"]["context"]["documentation"]
                .as_str()
                .is_some_and(|text| text.contains("doc")),
            "{explanation}"
        );
        assert!(
            explanation["explanation"]["context"]["metrics"]["lines"]
                .as_u64()
                .unwrap_or(0)
                > 0
        );
        assert_eq!(explanation["explanation"]["type"], "int");
        let mut restored = McpServer::new(Vec::new());
        initialize(
            &mut restored,
            Some(&workspace_id.to_string()),
            Some(&directory.path().display().to_string()),
            Some(&store_root),
        );
        restored
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "explain",
                    "arguments": {"node": "value"}
                },
            }))
            .expect("restored explain");
        let restored_explanation = tool_text(&last_value(&restored));
        assert_eq!(restored_explanation["explanation"]["type"], "int");
        assert!(
            restored_explanation["explanation"]["incoming"]
                .as_array()
                .expect("incoming")
                .iter()
                .any(|edge| edge["edge"]["kind"] == "accesses"),
            "{restored_explanation}"
        );
    }
    #[test]
    fn refresh_reindexes_changed_files() {
        let directory = tempdir().expect("temp dir");
        fs::create_dir_all(directory.path().join("src")).expect("src dir");
        fs::write(
            directory.path().join("src/lib.rs"),
            b"fn alpha() {}
",
        )
        .expect("source");
        let workspace_id = WorkspaceId::new();
        let mut server = McpServer::new(Vec::new());
        initialize(
            &mut server,
            Some(&workspace_id.to_string()),
            Some(&directory.path().display().to_string()),
            None,
        );
        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "query", "arguments": {"query": "alpha"}},
            }))
            .expect("query");
        assert_eq!(
            tool_text(&last_value(&server))["hits"][0]["node"]["name"],
            "alpha"
        );

        fs::write(
            directory.path().join("src/lib.rs"),
            b"fn alpha() {}
fn gamma() {}
",
        )
        .expect("updated source");
        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "refresh", "arguments": {}},
            }))
            .expect("refresh");
        assert_eq!(tool_text(&last_value(&server))["refreshed"], true);

        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {"name": "query", "arguments": {"query": "gamma"}},
            }))
            .expect("query after refresh");
        assert_eq!(
            tool_text(&last_value(&server))["hits"][0]["node"]["name"],
            "gamma"
        );
    }
    #[test]
    fn consolidated_tools_route_to_legacy_handlers() {
        let directory = tempdir().expect("temp dir");
        fs::create_dir_all(directory.path().join("src")).expect("src dir");
        fs::write(
            directory.path().join("src/lib.rs"),
            b"fn alpha() { beta(); }
fn beta() {}
",
        )
        .expect("source");
        let mut server = McpServer::new(Vec::new());
        let workspace_id = WorkspaceId::new().to_string();
        initialize(
            &mut server,
            Some(&workspace_id),
            Some(&directory.path().display().to_string()),
            None,
        );

        let root = directory.path().display().to_string();
        for (id, name, arguments) in [
            (2, "help", json!({})),
            (12, "search", json!({"query": "beta", "root": root.clone()})),
            (
                13,
                "ast_query",
                json!({
                    "path": "src/lib.rs",
                    "query": "(function_item name: (identifier) @name)",
                    "root": root.clone()
                }),
            ),
            (
                3,
                "inspect",
                json!({"view": "explain", "node": "beta", "root": root.clone()}),
            ),
            (
                4,
                "analyze",
                json!({"analysis": "affected", "node": "beta", "root": root.clone()}),
            ),
            (
                5,
                "workspace",
                json!({"action": "status", "root": root.clone()}),
            ),
            (6, "workspace", json!({"action": "help"})),
        ] {
            server
                .handle(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "tools/call",
                    "params": {"name": name, "arguments": arguments},
                }))
                .expect("call");
            assert!(
                last_value(&server)["result"].is_object(),
                "{name}: {}",
                last_value(&server)
            );
        }

        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "search",
                    "arguments": {"query": "beta", "root": root.clone(), "workspace": workspace_id}
                },
            }))
            .expect("workspace selector");
        let selected = tool_text(&last_value(&server));
        assert_eq!(selected["workspace"]["workspaceId"], workspace_id);
        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": {
                    "name": "workspace",
                    "arguments": {"action": "list"}
                },
            }))
            .expect("workspace list");
        let listed = tool_text(&last_value(&server));
        assert_eq!(listed["activeWorkspaceId"], workspace_id);
        assert!(
            listed["workspaces"]
                .as_array()
                .is_some_and(|workspaces| workspaces.iter().any(|workspace| {
                    workspace["label"]
                        .as_str()
                        .is_some_and(|label| !label.is_empty())
                })),
            "{listed}"
        );
    }
    #[test]
    fn legacy_tool_names_are_not_public() {
        for name in [
            "help",
            "search",
            "inspect",
            "analyze",
            "workspace",
            "export",
        ] {
            assert!(is_public_tool(name));
        }
        for name in [
            "query", "explain", "tree", "ast", "path", "affected", "status", "refresh",
        ] {
            assert!(!is_public_tool(name));
        }
    }
    #[test]
    fn path_name_and_symbol_prefix_disambiguate_duplicate_names() {
        let directory = tempdir().expect("temp dir");
        fs::create_dir_all(directory.path().join("src")).expect("src dir");
        fs::write(
            directory.path().join("src/a.rs"),
            b"fn quick_sort() {}
",
        )
        .expect("a");
        fs::write(
            directory.path().join("src/b.rs"),
            b"fn quick_sort() {}
",
        )
        .expect("b");
        let root = directory.path().display().to_string();
        let mut server = McpServer::new(Vec::new());
        initialize(
            &mut server,
            Some(&WorkspaceId::new().to_string()),
            Some(&root),
            None,
        );
        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "search",
                    "arguments": {"query": "quick_sort", "root": root}
                }
            }))
            .expect("search");
        let hits = tool_text(&last_value(&server));
        let matches = hits["hits"].as_array().expect("hits");
        assert_eq!(matches.len(), 2);
        let selector = matches[0]["selector"].as_str().expect("selector");
        assert!(selector.ends_with("#quick_sort"));
        let id = matches[0]["node"]["id"].as_str().expect("id");
        let prefix = id.rsplit_once(':').map_or(id, |(prefix, _)| prefix);

        for node in [selector, prefix] {
            server
                .handle(json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": {
                        "name": "inspect",
                        "arguments": {"view": "explain", "node": node, "root": root}
                    }
                }))
                .expect("inspect");
            assert!(
                tool_text(&last_value(&server))["explanation"]["node"]["name"] == "quick_sort",
                "{node}"
            );
        }
    }
    #[test]
    fn ast_query_presets_are_language_aware() {
        let directory = tempdir().expect("temp dir");
        fs::write(
            directory.path().join("quick.py"),
            b"def quick_sort(items):
    return items
",
        )
        .expect("python");
        let root = directory.path().display().to_string();
        let mut server = McpServer::new(Vec::new());
        initialize(
            &mut server,
            Some(&WorkspaceId::new().to_string()),
            Some(&root),
            None,
        );
        server
            .handle(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "ast_query",
                    "arguments": {"path": "quick.py", "preset": "functions", "root": root}
                }
            }))
            .expect("preset");
        let preset = tool_text(&last_value(&server));
        assert_eq!(preset["preset"], "functions");
        assert!(
            preset["matches"]
                .as_array()
                .is_some_and(|matches| !matches.is_empty()),
            "{preset}"
        );

        let error = server
            .call_tool_inner(
                "ast_query",
                &json!({
                    "path": "quick.py",
                    "query": "(function_item name: (identifier) @name)",
                    "root": root
                }),
            )
            .expect_err("rust query on python");
        assert!(
            error.contains("invalid Tree-sitter query for Python"),
            "{error}"
        );
        assert!(error.contains("preset="), "{error}");
    }
}
