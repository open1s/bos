use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::Mutex;

use super::http_transport::HttpTransport;
use super::protocol::{
    JsonRpcRequest, JsonRpcResponse, McpPrompt, McpResource, McpResourceTemplate,
    ReadResourceResult, ServerCapabilities, ToolDefinition,
};
use super::transport::StdioTransport;

/// Connection state for MCP client
#[derive(Debug, Clone, PartialEq)]
pub enum ConnectionState {
    /// Not yet initialized
    Disconnected,
    /// Attempting to connect
    Connecting,
    /// Successfully connected and initialized
    Connected,
    /// Connection lost, attempting to recover
    Reconnecting,
    /// Connection failed
    Failed(String),
}

/// Detailed health status for MCP client
#[derive(Debug, Clone)]
pub struct McpHealthStatus {
    /// Current connection state
    pub state: ConnectionState,
    /// Whether the client is initialized
    pub initialized: bool,
    /// Last successful ping time (None if never pinged successfully)
    pub last_ping: Option<Instant>,
    /// Last error message if any
    pub last_error: Option<String>,
    /// Number of restart attempts
    pub restart_count: u32,
    /// Time since last successful communication
    pub idle_duration: Option<Duration>,
}

/// Errors raised by [`McpClient`].
#[derive(Error, Debug)]
pub enum McpError {
    /// The stdio transport failed.
    #[error("Transport error: {0}")]
    Transport(#[from] super::transport::TransportError),

    /// The HTTP transport failed.
    #[error("HTTP transport error: {0}")]
    HttpTransport(String),

    /// The server sent a malformed message.
    #[error("Protocol error: {0}")]
    Protocol(String),

    /// Serialization or deserialization failed.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// The server returned a JSON-RPC error.
    #[error("Server error: {code} {message}")]
    Server {
        /// Numeric JSON-RPC error code.
        code: i32,
        /// Error message from the server.
        message: String,
    },

    /// A method was called before `initialize`.
    #[error("Not initialized")]
    NotInitialized,

    /// The call exceeded its deadline (issue #331). The connection is
    /// retired: a late response must not be misattributed to a later call.
    #[error("MCP call {method} timed out after {ms}ms; the connection was retired")]
    Timeout {
        /// The JSON-RPC method that timed out.
        method: String,
        /// The deadline in milliseconds.
        ms: u64,
    },

    /// The `initialize` handshake failed.
    #[error("Initialization failed: {0}")]
    InitFailed(String),
}

impl From<McpError> for crate::error::ToolError {
    fn from(e: McpError) -> Self {
        crate::error::ToolError::Failed(e.to_string())
    }
}

/// A JSON-RPC client for one MCP server, over stdio or HTTP.
pub struct McpClient {
    transport: Arc<Mutex<TransportBackend>>,
    request_id: std::sync::atomic::AtomicU64,
    capabilities: std::sync::Mutex<Option<ServerCapabilities>>,
    initialized: std::sync::atomic::AtomicBool,
    // Health tracking
    state: std::sync::Mutex<ConnectionState>,
    last_ping: std::sync::Mutex<Option<Instant>>,
    last_error: std::sync::Mutex<Option<String>>,
    restart_count: std::sync::atomic::AtomicU32,
    last_communication: std::sync::Mutex<Option<Instant>>,
    /// The per-call deadline, including time spent waiting for the transport
    /// lock (issue #331).
    call_timeout: Duration,
    /// Set when a call was abandoned at its deadline: the response stream is
    /// ambiguous, so further calls refuse until restart() re-establishes it.
    retired: std::sync::atomic::AtomicBool,
    client_handler: Option<Arc<dyn McpClientHandler>>,
}

/// Host-controlled handling of server requests.
#[async_trait::async_trait]
pub trait McpClientHandler: Send + Sync {
    /// Whether the host offers this protocol method to the server.
    fn supports(&self, method: &str) -> bool;

    /// Handle a request after applying host consent and validation policies.
    async fn handle(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, super::protocol::JsonRpcError>;

    /// Observe a server notification without granting it authority.
    async fn notification(&self, _method: &str, _params: serde_json::Value) {}
}

pub(crate) async fn answer_request(
    handler: Option<&dyn McpClientHandler>,
    message: &serde_json::Value,
) -> serde_json::Value {
    let id = message["id"].clone();
    let method = message["method"].as_str().unwrap_or("");
    let result = if method == "ping" {
        Ok(serde_json::json!({}))
    } else if let Some(handler) = handler
        && matches!(
            method,
            "roots/list" | "sampling/createMessage" | "elicitation/create"
        )
        && handler.supports(method)
    {
        handler
            .handle(
                method,
                message
                    .get("params")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({})),
            )
            .await
    } else {
        Err(super::protocol::JsonRpcError {
            code: -32601,
            message: format!("Method not found: {method}"),
            data: None,
        })
    };
    match result {
        Ok(result) => serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(error) => serde_json::json!({"jsonrpc": "2.0", "id": id, "error": error}),
    }
}

#[allow(clippy::large_enum_variant)]
enum TransportBackend {
    Stdio(StdioTransport),
    Http(HttpTransport),
}

impl McpClient {
    /// Spawn an MCP server process and connect over stdio.
    pub async fn spawn(command: &str, args: &[&str]) -> Result<Self, McpError> {
        Self::spawn_with(command, args, &[], None).await
    }

    /// Spawn an MCP server with its own environment and working directory.
    pub async fn spawn_with(
        command: &str,
        args: &[&str],
        env: &[(&str, &str)],
        cwd: Option<&std::path::Path>,
    ) -> Result<Self, McpError> {
        let transport = StdioTransport::spawn_with(command, args, env, cwd).await?;
        Ok(Self {
            transport: Arc::new(Mutex::new(TransportBackend::Stdio(transport))),
            request_id: std::sync::atomic::AtomicU64::new(1),
            capabilities: std::sync::Mutex::new(None),
            initialized: std::sync::atomic::AtomicBool::new(false),
            state: std::sync::Mutex::new(ConnectionState::Disconnected),
            last_ping: std::sync::Mutex::new(None),
            last_error: std::sync::Mutex::new(None),
            restart_count: std::sync::atomic::AtomicU32::new(0),
            last_communication: std::sync::Mutex::new(None),
            call_timeout: Duration::from_secs(60),
            retired: std::sync::atomic::AtomicBool::new(false),
            client_handler: None,
        })
    }

    /// An egress slot with no gate installed.
    fn empty_egress_slot() -> super::http_transport::EgressSlot {
        std::sync::Arc::new(std::sync::Mutex::new(None))
    }

    /// Create a client that talks to `base_url` over HTTP.
    pub fn connect_http(base_url: impl Into<String>) -> Self {
        Self::connect_http_with_egress(base_url, Self::empty_egress_slot())
    }

    /// Create an HTTP client whose requests share `egress` with its pool.
    pub fn connect_http_with_egress(
        base_url: impl Into<String>,
        egress: super::http_transport::EgressSlot,
    ) -> Self {
        Self::connect_http_with_headers(base_url, Vec::new(), egress)
    }

    /// Create an HTTP client whose requests carry `headers`.
    pub fn connect_http_with_headers(
        base_url: impl Into<String>,
        headers: Vec<(String, String)>,
        egress: super::http_transport::EgressSlot,
    ) -> Self {
        Self {
            transport: Arc::new(Mutex::new(TransportBackend::Http(
                HttpTransport::with_egress(base_url, egress).with_headers(headers),
            ))),
            request_id: std::sync::atomic::AtomicU64::new(1),
            capabilities: std::sync::Mutex::new(None),
            initialized: std::sync::atomic::AtomicBool::new(false),
            state: std::sync::Mutex::new(ConnectionState::Disconnected),
            last_ping: std::sync::Mutex::new(None),
            last_error: std::sync::Mutex::new(None),
            restart_count: std::sync::atomic::AtomicU32::new(0),
            last_communication: std::sync::Mutex::new(None),
            call_timeout: Duration::from_secs(60),
            retired: std::sync::atomic::AtomicBool::new(false),
            client_handler: None,
        }
    }

    /// Perform the MCP handshake and return the server capabilities.
    /// Set the per-call deadline (issue #331). Applies to every call,
    /// including the wait for the shared transport lock.
    pub fn with_call_timeout(mut self, timeout: Duration) -> Self {
        self.call_timeout = timeout;
        self
    }

    /// Install an opt-in handler. The handler must not call
    /// back into this client while handling a request.
    pub fn with_client_handler(mut self, handler: Arc<dyn McpClientHandler>) -> Self {
        self.client_handler = Some(handler);
        self
    }

    fn client_capabilities(&self) -> serde_json::Value {
        let mut caps = serde_json::Map::new();
        if let Some(handler) = &self.client_handler {
            for (method, name) in [
                ("roots/list", "roots"),
                ("sampling/createMessage", "sampling"),
                ("elicitation/create", "elicitation"),
            ] {
                if handler.supports(method) {
                    caps.insert(
                        name.into(),
                        if name == "elicitation" {
                            serde_json::json!({"form": {}})
                        } else {
                            serde_json::json!({})
                        },
                    );
                }
            }
        }
        caps.into()
    }

    /// Run the MCP initialize handshake and cache the server capabilities.
    pub async fn initialize(&self) -> Result<ServerCapabilities, McpError> {
        if self.initialized.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(McpError::InitFailed("Already initialized".into()));
        }
        let resp = self
            .call(
                "initialize",
                Some(serde_json::json!({
                    "protocolVersion": super::protocol::PROTOCOL_VERSION,
                    "capabilities": self.client_capabilities(),
                    "clientInfo": {
                        "name": "brainos-agent",
                        "version": "1.0.0"
                    }
                })),
            )
            .await;

        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                *self.state.lock().unwrap() = ConnectionState::Failed(e.to_string());
                *self.last_error.lock().unwrap() = Some(e.to_string());
                return Err(e);
            }
        };

        if let Some(error) = resp.error {
            return Err(McpError::InitFailed(error.message));
        }

        let version = resp
            .result
            .as_ref()
            .and_then(|result| result.get("protocolVersion"))
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| McpError::InitFailed("missing protocolVersion".into()))?;
        if !super::protocol::supported_version(version) {
            return Err(McpError::InitFailed(format!(
                "unsupported protocol version {version}"
            )));
        }
        if let TransportBackend::Http(transport) = &*self.transport.lock().await {
            transport.set_protocol_version(version);
        }

        let capabilities = resp
            .result
            .as_ref()
            .and_then(|v| v.get("capabilities"))
            .cloned()
            .unwrap_or(serde_json::json!({"tools": false, "resources": false, "prompts": false}));

        let caps: ServerCapabilities =
            serde_json::from_value(capabilities).map_err(|e| McpError::Protocol(e.to_string()))?;

        *self.capabilities.lock().unwrap() = Some(caps.clone());
        self.initialized
            .store(true, std::sync::atomic::Ordering::SeqCst);
        *self.state.lock().unwrap() = ConnectionState::Connected;

        let notified = self.notify("notifications/initialized", None).await;
        if let Err(error) = notified {
            *self.last_error.lock().unwrap() = Some(error.to_string());
        }

        Ok(caps)
    }

    /// Whether the handshake has completed.
    pub fn is_initialized(&self) -> bool {
        self.initialized.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Get detailed health status of the MCP client
    pub fn health_status(&self) -> McpHealthStatus {
        let state = self.state.lock().unwrap().clone();
        let initialized = self.is_initialized();
        let last_ping = *self.last_ping.lock().unwrap();
        let last_error = self.last_error.lock().unwrap().clone();
        let restart_count = self.restart_count.load(std::sync::atomic::Ordering::SeqCst);

        let idle_duration = self
            .last_communication
            .lock()
            .unwrap()
            .map(|instant| instant.elapsed());

        McpHealthStatus {
            state,
            initialized,
            last_ping,
            last_error,
            restart_count,
            idle_duration,
        }
    }

    /// Restart the MCP client connection
    pub async fn restart(&self) -> Result<ServerCapabilities, McpError> {
        // Update state to reconnecting
        *self.state.lock().unwrap() = ConnectionState::Reconnecting;

        // Increment restart count
        self.restart_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        // Reset initialized flag to allow re-initialization
        self.initialized
            .store(false, std::sync::atomic::Ordering::SeqCst);

        // A restart re-establishes the exchange, so an abandoned request's
        // retirement no longer applies (issue #331).
        self.retired
            .store(false, std::sync::atomic::Ordering::SeqCst);

        // Clear capabilities to force re-fetch
        *self.capabilities.lock().unwrap() = None;

        // Re-initialize
        match self.initialize().await {
            Ok(caps) => {
                *self.state.lock().unwrap() = ConnectionState::Connected;
                *self.last_error.lock().unwrap() = None;
                Ok(caps)
            }
            Err(e) => {
                *self.state.lock().unwrap() = ConnectionState::Failed(e.to_string());
                *self.last_error.lock().unwrap() = Some(e.to_string());
                Err(e)
            }
        }
    }

    /// List the tools the server exposes.
    pub async fn list_tools(&self) -> Result<Vec<ToolDefinition>, McpError> {
        self.list_pages("tools/list", "tools").await
    }

    async fn list_pages<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        field: &str,
    ) -> Result<Vec<T>, McpError> {
        let mut cursor: Option<String> = None;
        let mut seen = std::collections::HashSet::new();
        let mut items = Vec::new();
        for _ in 0..1000 {
            let params = cursor
                .as_ref()
                .map(|cursor| serde_json::json!({"cursor": cursor}));
            let response = self.call(method, params).await?;
            if let Some(error) = response.error {
                return Err(McpError::Server {
                    code: error.code,
                    message: error.message,
                });
            }
            let result = response
                .result
                .ok_or_else(|| McpError::Protocol(format!("{method} returned no result")))?;
            let page = result.get(field).cloned().unwrap_or_else(|| result.clone());
            let page: Vec<T> = serde_json::from_value(page)
                .map_err(|error| McpError::Protocol(format!("{method}: {error}")))?;
            items.extend(page);
            if items.len() > 100_000 {
                return Err(McpError::Protocol(format!(
                    "{method} exceeded the item limit"
                )));
            }
            cursor = result
                .get("nextCursor")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            match &cursor {
                Some(next) if !seen.insert(next.clone()) => {
                    return Err(McpError::Protocol(format!(
                        "{method} repeated a pagination cursor"
                    )));
                }
                Some(_) => {}
                None => return Ok(items),
            }
        }
        Err(McpError::Protocol(format!(
            "{method} exceeded the page limit"
        )))
    }

    /// Invoke a tool by name with JSON arguments.
    pub async fn call_tool(
        &self,
        name: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, McpError> {
        // The engine's call id is framework metadata; third-party MCP servers
        // must only see the arguments the model supplied.
        let args = react::tool::without_framework_metadata(args);
        let resp = self
            .call(
                "tools/call",
                Some(serde_json::json!({
                    "name": name,
                    "arguments": args
                })),
            )
            .await?;

        if let Some(error) = resp.error {
            return Err(McpError::Server {
                code: error.code,
                message: error.message,
            });
        }

        let result = resp
            .result
            .ok_or_else(|| McpError::Protocol("No result in response".to_string()))?;

        Self::parse_tool_call_result(result)
    }

    /// List the resources the server exposes.
    pub async fn list_resources(&self) -> Result<Vec<McpResource>, McpError> {
        self.list_pages("resources/list", "resources").await
    }

    /// List URI templates, including every page.
    pub async fn list_resource_templates(&self) -> Result<Vec<McpResourceTemplate>, McpError> {
        self.list_pages("resources/templates/list", "resourceTemplates")
            .await
    }

    /// Read one resource by URI.
    pub async fn read_resource(&self, uri: &str) -> Result<ReadResourceResult, McpError> {
        let resp = self
            .call(
                "resources/read",
                Some(serde_json::json!({
                    "uri": uri
                })),
            )
            .await?;

        if let Some(error) = resp.error {
            return Err(McpError::Server {
                code: error.code,
                message: error.message,
            });
        }

        match resp.result {
            Some(result) => {
                let content: ReadResourceResult = serde_json::from_value(result)
                    .map_err(|e| McpError::Protocol(e.to_string()))?;
                Ok(content)
            }
            None => Err(McpError::Protocol("No result in response".to_string())),
        }
    }

    /// List the prompts the server exposes, or an empty list on error.
    pub async fn list_prompts(&self) -> Vec<McpPrompt> {
        self.try_list_prompts().await.unwrap_or_default()
    }

    /// List prompts with errors preserved for callers that need diagnostics.
    pub async fn try_list_prompts(&self) -> Result<Vec<McpPrompt>, McpError> {
        self.list_pages("prompts/list", "prompts").await
    }

    /// Fetch one prompt by name, with optional arguments.
    pub async fn get_prompt(
        &self,
        name: &str,
        arguments: Option<serde_json::Value>,
    ) -> Result<crate::mcp::GetPromptResult, McpError> {
        let mut params = serde_json::Map::new();
        params.insert(
            "name".to_string(),
            serde_json::Value::String(name.to_string()),
        );
        if let Some(args) = arguments {
            params.insert("arguments".to_string(), args);
        }
        let resp = self
            .call("prompts/get", Some(serde_json::Value::Object(params)))
            .await?;

        if let Some(error) = resp.error {
            return Err(McpError::Server {
                code: error.code,
                message: error.message,
            });
        }

        let result = resp
            .result
            .ok_or_else(|| McpError::Protocol("No result in response".to_string()))?;

        Self::parse_prompt_result(result)
    }

    async fn request_result(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, McpError> {
        let response = self.call(method, params).await?;
        if let Some(error) = response.error {
            return Err(McpError::Server {
                code: error.code,
                message: error.message,
            });
        }
        response
            .result
            .ok_or_else(|| McpError::Protocol(format!("{method} returned no result")))
    }

    /// Subscribe to changes for a resource when the server supports subscriptions.
    pub async fn subscribe_resource(&self, uri: &str) -> Result<(), McpError> {
        self.request_result("resources/subscribe", Some(serde_json::json!({"uri": uri})))
            .await?;
        Ok(())
    }

    /// Stop a resource subscription.
    pub async fn unsubscribe_resource(&self, uri: &str) -> Result<(), McpError> {
        self.request_result(
            "resources/unsubscribe",
            Some(serde_json::json!({"uri": uri})),
        )
        .await?;
        Ok(())
    }

    /// Request argument completions for a prompt or resource template.
    pub async fn complete(
        &self,
        reference: serde_json::Value,
        argument: serde_json::Value,
        context: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, McpError> {
        let mut params = serde_json::json!({"ref": reference, "argument": argument});
        if let Some(context) = context {
            params["context"] = context;
        }
        self.request_result("completion/complete", Some(params))
            .await
    }

    /// Set the server's logging threshold.
    pub async fn set_logging_level(&self, level: &str) -> Result<(), McpError> {
        self.request_result(
            "logging/setLevel",
            Some(serde_json::json!({"level": level})),
        )
        .await?;
        Ok(())
    }

    /// Send a liveness probe.
    pub async fn ping(&self) -> Result<(), McpError> {
        self.request_result("ping", None).await?;
        *self.last_ping.lock().unwrap() = Some(Instant::now());
        Ok(())
    }

    /// The capabilities captured during initialization, if any.
    pub async fn get_capabilities(&self) -> Option<ServerCapabilities> {
        self.capabilities.lock().unwrap().clone()
    }

    async fn call(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<JsonRpcResponse, McpError> {
        if self.retired.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(McpError::Protocol(
                "MCP connection retired after an abandoned request; restart the server before calling again"
                    .to_string(),
            ));
        }
        match tokio::time::timeout(self.call_timeout, self.call_inner(method, params)).await {
            Ok(result) => result,
            Err(_elapsed) => {
                self.retired
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                let message = format!(
                    "call {method} exceeded {}ms; connection retired",
                    self.call_timeout.as_millis()
                );
                *self.state.lock().unwrap() = ConnectionState::Failed(message.clone());
                *self.last_error.lock().unwrap() = Some(message);
                Err(McpError::Timeout {
                    method: method.to_string(),
                    ms: self.call_timeout.as_millis() as u64,
                })
            }
        }
    }

    async fn call_inner(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<JsonRpcResponse, McpError> {
        let id = self
            .request_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let req = JsonRpcRequest::new(method, params, id);

        let mut guard = self.transport.lock().await;
        match &mut *guard {
            TransportBackend::Stdio(transport) => {
                let json = serde_json::to_vec(&req)?;
                transport.send(&json).await?;

                let mut buffer = String::with_capacity(8192);
                let mut iterations = 0u64;
                const MAX_ITERATIONS: u64 = 10_000;

                loop {
                    iterations += 1;
                    if iterations > MAX_ITERATIONS {
                        return Err(McpError::Protocol(format!(
                            "Exceeded {MAX_ITERATIONS} non-response lines waiting for request id={id} method={method}"
                        )));
                    }

                    buffer.clear();
                    if buffer.capacity() < 65536 {
                        buffer.reserve(65536 - buffer.capacity());
                    }
                    transport.recv_line(&mut buffer).await?;
                    if buffer.is_empty() {
                        continue;
                    }

                    let Ok(message) = serde_json::from_str::<serde_json::Value>(&buffer) else {
                        // Not a protocol frame; a stray log line must not
                        // desynchronize the exchange.
                        continue;
                    };
                    if message.get("method").is_some() {
                        if let Some(request_id) = message.get("id")
                            && !request_id.is_null()
                        {
                            let reply =
                                answer_request(self.client_handler.as_deref(), &message).await;
                            transport.send(&serde_json::to_vec(&reply)?).await?;
                        } else if let Some(handler) = &self.client_handler
                            && let Some(method) =
                                message.get("method").and_then(serde_json::Value::as_str)
                        {
                            handler
                                .notification(
                                    method,
                                    message
                                        .get("params")
                                        .cloned()
                                        .unwrap_or(serde_json::Value::Null),
                                )
                                .await;
                        }
                        continue;
                    }

                    if let Ok(resp) = serde_json::from_value::<JsonRpcResponse>(message)
                        && resp.id == serde_json::json!(id)
                    {
                        return Ok(resp);
                    }
                }
            }
            TransportBackend::Http(transport) => {
                let body = transport
                    .send_with_handler(&serde_json::to_value(&req)?, self.client_handler.clone())
                    .await
                    .map_err(|e| McpError::HttpTransport(e.to_string()))?;
                serde_json::from_str(&body)
                    .map_err(|e| McpError::Protocol(format!("HTTP response parse error: {e}")))
            }
        }
    }

    async fn notify(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<(), McpError> {
        let mut req = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method
        });
        if let Some(params) = params {
            req["params"] = params;
        }
        let json = serde_json::to_vec(&req)?;
        let mut guard = self.transport.lock().await;
        match &mut *guard {
            TransportBackend::Stdio(transport) => {
                transport.send(&json).await?;
            }
            TransportBackend::Http(transport) => {
                transport
                    .send(&req)
                    .await
                    .map_err(|e| McpError::HttpTransport(e.to_string()))?;
            }
        }
        Ok(())
    }

    fn parse_tool_call_result(result: serde_json::Value) -> Result<serde_json::Value, McpError> {
        if result
            .get("isError")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            let message = result
                .get("content")
                .and_then(|v| v.as_array())
                .and_then(|items| {
                    items
                        .iter()
                        .find_map(|item| item.get("text").and_then(|v| v.as_str()))
                })
                .map(|s| s.to_string())
                .or_else(|| {
                    result
                        .get("error")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                })
                .unwrap_or_else(|| "MCP tool call returned isError=true".to_string());

            return Err(McpError::Protocol(message));
        }

        Ok(result)
    }

    /// Parse a `prompts/get` result payload into [`GetPromptResult`].
    fn parse_prompt_result(
        result: serde_json::Value,
    ) -> Result<crate::mcp::GetPromptResult, McpError> {
        serde_json::from_value(result)
            .map_err(|e| McpError::Protocol(format!("malformed prompts/get result: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::McpClient;

    #[tokio::test]
    async fn http_stream_answers_server_requests_without_waiting_for_eof() {
        use std::io::{BufRead, Read, Write};
        struct Roots;
        #[async_trait::async_trait]
        impl super::McpClientHandler for Roots {
            fn supports(&self, method: &str) -> bool {
                method == "roots/list"
            }
            async fn handle(
                &self,
                _: &str,
                _: serde_json::Value,
            ) -> Result<serde_json::Value, super::super::protocol::JsonRpcError> {
                Ok(serde_json::json!({"roots": [{"uri": "file:///workspace"}]}))
            }
        }
        fn receive(stream: &mut std::net::TcpStream) -> serde_json::Value {
            let mut reader = std::io::BufReader::new(stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some((key, value)) = line.split_once(':')
                    && key.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            serde_json::from_slice(&body).unwrap()
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (done, wait) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let init = receive(&mut stream);
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nMcp-Session-Id: test\r\nConnection: close\r\n\r\n").unwrap();
            stream
                .write_all(b"data: {\"jsonrpc\":\"2.0\",\"id\":99,\"method\":\"roots/list\"}\n\n")
                .unwrap();
            stream.flush().unwrap();
            let (mut reply, _) = listener.accept().unwrap();
            assert_eq!(
                receive(&mut reply)["result"]["roots"][0]["uri"],
                "file:///workspace"
            );
            reply
                .write_all(
                    b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            write!(stream, "data: {}\n\n", serde_json::json!({"jsonrpc":"2.0","id":init["id"],"result":{"protocolVersion":"2025-06-18","capabilities":{}}})).unwrap();
            stream.flush().unwrap();
            let (mut notify, _) = listener.accept().unwrap();
            assert_eq!(receive(&mut notify)["method"], "notifications/initialized");
            notify
                .write_all(
                    b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            let _ = wait.recv_timeout(std::time::Duration::from_secs(5));
        });
        let client = McpClient::connect_http(format!("http://{address}/mcp"))
            .with_client_handler(std::sync::Arc::new(Roots))
            .with_call_timeout(std::time::Duration::from_secs(4));
        client.initialize().await.unwrap();
        done.send(()).unwrap();
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn paginated_discovery_and_opt_in_roots() {
        struct Roots;
        #[async_trait::async_trait]
        impl super::McpClientHandler for Roots {
            fn supports(&self, method: &str) -> bool {
                method == "roots/list"
            }

            async fn handle(
                &self,
                _: &str,
                _: serde_json::Value,
            ) -> Result<serde_json::Value, super::super::protocol::JsonRpcError> {
                Ok(serde_json::json!({"roots": [{"uri": "file:///workspace"}]}))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("server.py"),
            r#"
import json, sys
def read(): return json.loads(sys.stdin.readline())
def send(x):
    print(json.dumps(dict(jsonrpc="2.0", **x)), flush=True)
r = read()
assert r["params"]["capabilities"] == {"roots": {}}
send({"id": 99, "method": "roots/list"})
assert read()["result"]["roots"][0]["uri"] == "file:///workspace"
send({"id": r["id"], "result": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}}})
assert read()["method"] == "notifications/initialized"
for method, key, item in [
    ("tools/list", "tools", {"name": "a", "inputSchema": {"type": "object"}}),
    ("resources/list", "resources", {"uri": "test://a", "name": "a", "mimeType": "text/plain"}),
    ("prompts/list", "prompts", {"name": "a"}),
    ("resources/templates/list", "resourceTemplates", {"uriTemplate": "test://{id}", "name": "a"})
]:
    r = read()
    assert r["method"] == method
    send({"id": r["id"], "result": {key: [item], "nextCursor": "next"}})
    r = read()
    assert r["params"]["cursor"] == "next"
    send({"id": r["id"], "result": {key: [item]}})
"#,
        )
        .unwrap();
        let client = McpClient::spawn_with("python3", &["server.py"], &[], Some(dir.path()))
            .await
            .unwrap()
            .with_client_handler(std::sync::Arc::new(Roots));
        client.initialize().await.unwrap();
        let tools = client.list_tools().await.unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].input_schema["type"], "object");
        assert_eq!(
            client.list_resources().await.unwrap()[0]
                .mime_type
                .as_deref(),
            Some("text/plain")
        );
        assert_eq!(client.try_list_prompts().await.unwrap().len(), 2);
        assert_eq!(client.list_resource_templates().await.unwrap().len(), 2);
    }

    /// A server request is answered with JSON-RPC "method not found" before
    /// the real response is read, so the server is never left waiting.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_server_request_is_answered_before_the_response() {
        use std::process::Command;
        if Command::new("python3").arg("--version").output().is_err() {
            return;
        }
        let scratch = tempfile::tempdir().expect("scratch");
        std::fs::write(
            scratch.path().join("server.py"),
            r#"
import json, sys

def read():
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    return json.loads(line)

def write(value):
    sys.stdout.write(json.dumps(value) + "\n")
    sys.stdout.flush()

request = read()
write({"jsonrpc": "2.0", "method": "notifications/message",
       "params": {"level": "info", "data": "hello"}})
write({"jsonrpc": "2.0", "id": 99, "method": "roots/list"})
answer = read()
assert answer.get("id") == 99, answer
assert answer.get("error", {}).get("code") == -32601, answer
write({"jsonrpc": "2.0", "id": 100, "method": "ping"})
answer = read()
assert answer.get("id") == 100, answer
assert answer.get("result") == {}, answer
write({"jsonrpc": "2.0", "id": request["id"],
       "result": {"protocolVersion": "2025-03-26", "capabilities": {},
                  "serverInfo": {"name": "probe", "version": "1"}}})
for _ in sys.stdin:
    pass
"#,
        )
        .expect("server script");

        let client = McpClient::spawn_with("python3", &["server.py"], &[], Some(scratch.path()))
            .await
            .expect("client")
            .with_call_timeout(std::time::Duration::from_secs(5));
        client
            .initialize()
            .await
            .expect("a server request does not break initialization");
    }

    /// A server that answers requests but rejects notifications with 400.
    fn serve_rejecting_notifications() -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for stream in listener.incoming().take(8) {
                let Ok(mut stream) = stream else { continue };
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                let body = loop {
                    let read = stream.read(&mut chunk).expect("read");
                    if read == 0 {
                        break Vec::new();
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&buffer).to_string();
                    let Some(split) = text.find("\r\n\r\n") else {
                        continue;
                    };
                    let length = text[..split]
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    let body = &buffer[split + 4..];
                    if body.len() >= length {
                        break body[..length].to_vec();
                    }
                };
                let request: serde_json::Value =
                    serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                let requested = request.get("id").is_some();
                let answer = if requested {
                    let result = match request["method"].as_str().unwrap_or_default() {
                        "initialize" => serde_json::json!({
                            "protocolVersion": "2025-03-26",
                            "capabilities": {},
                            "serverInfo": {"name": "probe", "version": "1"}
                        }),
                        _ => serde_json::json!({"tools": []}),
                    };
                    serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": result})
                } else {
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "error": {"code": -32700, "message": "missing field id"}
                    })
                };
                let status = if requested {
                    "200 OK"
                } else {
                    "400 Bad Request"
                };
                let payload = answer.to_string();
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        format!("http://{address}/mcp")
    }

    /// A server that records every JSON-RPC request it receives.
    fn capture_requests() -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("addr");
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = captured.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(8) {
                let Ok(mut stream) = stream else { continue };
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                let body = loop {
                    let read = stream.read(&mut chunk).expect("read");
                    if read == 0 {
                        break Vec::new();
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&buffer).to_string();
                    let Some(split) = text.find("\r\n\r\n") else {
                        continue;
                    };
                    let length = text[..split]
                        .lines()
                        .find_map(|line| {
                            line.to_lowercase()
                                .strip_prefix("content-length:")
                                .map(|value| value.trim().to_string())
                        })
                        .and_then(|value| value.parse::<usize>().ok())
                        .unwrap_or(0);
                    let body = &buffer[split + 4..];
                    if body.len() >= length {
                        break body[..length].to_vec();
                    }
                };
                let request: serde_json::Value =
                    serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                seen.lock().unwrap().push(request.clone());
                let requested = request.get("id").is_some();
                let answer = if requested {
                    let result = match request["method"].as_str().unwrap_or_default() {
                        "initialize" => serde_json::json!({
                            "protocolVersion": "2025-03-26",
                            "capabilities": {},
                            "serverInfo": {"name": "probe", "version": "1"}
                        }),
                        "tools/call" => serde_json::json!({
                            "content": [{"type": "text", "text": "ok"}]
                        }),
                        _ => serde_json::json!({}),
                    };
                    serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": result})
                } else {
                    serde_json::json!({"jsonrpc": "2.0", "id": null, "result": {}})
                };
                let payload = answer.to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (format!("http://{address}/mcp"), captured)
    }

    /// Framework call metadata never reaches the MCP server's arguments.
    #[tokio::test]
    async fn framework_metadata_is_not_forwarded_to_the_mcp_server() {
        let (url, captured) = capture_requests();
        let client =
            McpClient::connect_http_with_headers(url, Vec::new(), McpClient::empty_egress_slot());
        client.initialize().await.expect("handshake");
        client
            .call_tool(
                "echo",
                serde_json::json!({
                    "text": "hello",
                    react::tool::CALL_ID_ARG: "call-1"
                }),
            )
            .await
            .expect("tool call");
        let requests = captured.lock().unwrap();
        let call = requests
            .iter()
            .find(|request| request["method"] == "tools/call")
            .expect("the tool call reached the server");
        assert_eq!(
            call["params"]["arguments"],
            serde_json::json!({"text": "hello"})
        );
    }

    /// The handshake stands when the courtesy notification is refused.
    #[tokio::test]
    async fn a_rejected_initialized_notification_does_not_fail_the_connection() {
        let client = McpClient::connect_http_with_headers(
            serve_rejecting_notifications(),
            Vec::new(),
            McpClient::empty_egress_slot(),
        );
        client
            .initialize()
            .await
            .expect("a 400 on the notification is not a failed handshake");
        let tools = client
            .list_tools()
            .await
            .expect("the connection still works");
        assert!(tools.is_empty());
    }

    #[test]
    fn parse_tool_call_result_accepts_success_payload() {
        let payload = serde_json::json!({
            "content": [{"type": "text", "text": "ok"}]
        });

        let parsed = McpClient::parse_tool_call_result(payload.clone()).unwrap();
        assert_eq!(parsed, payload);
    }

    #[test]
    fn parse_tool_call_result_rejects_is_error_payload() {
        let payload = serde_json::json!({
            "isError": true,
            "content": [{"type": "text", "text": "tool failed"}]
        });

        let err = McpClient::parse_tool_call_result(payload).unwrap_err();
        assert!(err.to_string().contains("tool failed"));
    }

    #[test]
    fn parse_tool_call_result_accepts_empty_content() {
        let payload = serde_json::json!({
            "content": []
        });
        assert!(McpClient::parse_tool_call_result(payload).is_ok());
    }

    #[test]
    fn parse_tool_call_result_handles_error_field() {
        let payload = serde_json::json!({
            "isError": true,
            "error": "something went wrong"
        });
        let err = McpClient::parse_tool_call_result(payload).unwrap_err();
        assert!(err.to_string().contains("something went wrong"));
    }

    #[test]
    fn parse_tool_call_result_default_message() {
        let payload = serde_json::json!({
            "isError": true
        });
        let err = McpClient::parse_tool_call_result(payload).unwrap_err();
        assert!(err.to_string().contains("isError=true"));
    }

    #[test]
    fn parse_prompt_result_accepts_messages_and_description() {
        let payload = serde_json::json!({
            "description": "Review a diff",
            "messages": [
                {"role": "user", "content": {"type": "text", "text": "Review this"}}
            ]
        });
        let parsed = McpClient::parse_prompt_result(payload).expect("parses");
        assert_eq!(parsed.description.as_deref(), Some("Review a diff"));
        assert_eq!(parsed.messages.len(), 1);
        assert_eq!(parsed.messages[0].role, "user");
    }

    #[test]
    fn parse_prompt_result_defaults_missing_fields() {
        let parsed = McpClient::parse_prompt_result(serde_json::json!({})).expect("parses");
        assert!(parsed.description.is_none());
        assert!(parsed.messages.is_empty());
    }

    #[test]
    fn parse_prompt_result_rejects_wrong_shape() {
        let err = McpClient::parse_prompt_result(serde_json::json!({"messages": "nope"}))
            .expect_err("wrong shape refused");
        assert!(err.to_string().contains("malformed prompts/get result"));
    }
}

#[cfg(all(test, unix))]
mod deadline_tests {
    use super::*;

    /// A server that accepts the spawn but never answers: the call must hit
    /// its deadline, return a typed timeout, and retire the connection so a
    /// late response cannot be misattributed (issue #331).
    #[tokio::test]
    async fn a_hung_server_times_out_and_retires_the_connection() {
        let client = McpClient::spawn_with("sh", &["-c", "sleep 30"], &[], None)
            .await
            .expect("spawn");
        let client = client.with_call_timeout(Duration::from_millis(300));
        let error = client.initialize().await.unwrap_err();
        assert!(
            matches!(error, McpError::Timeout { .. }),
            "expected a typed timeout, got {error:?}"
        );
        // The connection is retired: the next call refuses without waiting.
        let error = client.list_tools().await.unwrap_err();
        assert!(
            error.to_string().contains("retired"),
            "expected retirement refusal, got {error:?}"
        );
    }
}
