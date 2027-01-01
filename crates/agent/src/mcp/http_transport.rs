/// A slot a turn installs its egress gate into.
pub type EgressSlot =
    std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<crate::policy::EgressGate>>>>;

/// Posts JSON-RPC messages to an MCP server over streamable HTTP.
pub struct HttpTransport {
    base_url: String,
    headers: Vec<(String, String)>,
    session_id: std::sync::Mutex<Option<String>>,
    protocol_version: std::sync::Mutex<String>,
    egress: EgressSlot,
}

/// Errors from the HTTP transport.
#[derive(Debug, Clone)]
pub enum HttpTransportError {
    /// The request or response was invalid.
    Http(String),
    /// The server could not be reached.
    Connect(String),
    /// The MCP session could not be established or used.
    Session(String),
}

impl std::fmt::Display for HttpTransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(s) => write!(f, "HTTP error: {s}"),
            Self::Connect(s) => write!(f, "Connection error: {s}"),
            Self::Session(s) => write!(f, "Session error: {s}"),
        }
    }
}

impl std::error::Error for HttpTransportError {}

/// One HTTP response captured off the async runtime.
#[derive(Debug)]
struct HttpResponse {
    status: u16,
    session_id: Option<String>,
    content_type: String,
    body: String,
}

/// Header names the transport owns; a configured value must not shadow them.
const RESERVED_HEADERS: [&str; 4] = [
    "accept",
    "content-type",
    "mcp-protocol-version",
    "mcp-session-id",
];

/// The configured headers a request may carry.
fn configured_headers(headers: &[(String, String)]) -> impl Iterator<Item = (&str, &str)> {
    headers.iter().filter_map(|(name, value)| {
        let lowered = name.to_ascii_lowercase();
        (!RESERVED_HEADERS.contains(&lowered.as_str())).then_some((name.as_str(), value.as_str()))
    })
}

/// Perform the request and drain the body on a blocking thread.
fn post_json(
    base_url: &str,
    session_id: Option<String>,
    body: Vec<u8>,
    headers: &[(String, String)],
    egress: Option<std::sync::Arc<crate::policy::EgressGate>>,
    protocol_version: &str,
) -> Result<HttpResponse, String> {
    post_json_with_handler(
        base_url,
        session_id,
        body,
        headers,
        egress,
        protocol_version,
        None,
    )
}

fn post_json_with_handler(
    base_url: &str,
    session_id: Option<String>,
    body: Vec<u8>,
    headers: &[(String, String)],
    egress: Option<std::sync::Arc<crate::policy::EgressGate>>,
    protocol_version: &str,
    callbacks: Option<(
        tokio::runtime::Handle,
        Option<std::sync::Arc<dyn super::client::McpClientHandler>>,
    )>,
) -> Result<HttpResponse, String> {
    let outgoing: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    let request_session = session_id.clone();
    let agent = match &egress {
        Some(gate) => ureq::Agent::with_parts(
            ureq::config::Config::default(),
            ureq::unversioned::transport::DefaultConnector::default(),
            crate::policy::PolicyResolver::new(gate.clone()),
        ),
        None => ureq::Agent::new_with_defaults(),
    };
    let mut request = agent
        .post(base_url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        // Required on HTTP requests by the MCP transport specification.
        .header("MCP-Protocol-Version", protocol_version);
    if let Some(sid) = &session_id {
        request = request.header("Mcp-Session-Id", sid.as_str());
    }
    for (name, value) in configured_headers(headers) {
        request = request.header(name, value);
    }

    let response = request.send(body.as_slice()).map_err(|error| {
        if let (Some(gate), Some((host, port))) = (
            egress.as_ref(),
            crate::policy::egress::host_and_port(base_url),
        ) && let Some(denial) = gate.denial(&host, port)
        {
            return gate.policy().refusal(&denial.decision);
        }
        format!("Request error: {error}")
    })?;

    let status = response.status().as_u16();
    let session_id = response
        .headers()
        .get("Mcp-Session-Id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or(request_session);
    let content_type = response
        .headers()
        .get("Content-Type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let (body, content_type) = if (200..=299).contains(&status)
        && content_type.contains("text/event-stream")
        && outgoing.get("method").is_some()
        && let Some(expected) = outgoing.get("id")
    {
        use std::io::{BufRead, Read};
        let mut reader = std::io::BufReader::new(response.into_body().into_reader());
        let mut data = String::new();
        let mut line = String::new();
        let mut found = None;
        for _ in 0..100_000 {
            line.clear();
            let count = (&mut reader)
                .take(16 * 1024 * 1024 + 1)
                .read_line(&mut line)
                .map_err(|error| format!("SSE read error: {error}"))?;
            if count == 0 {
                break;
            }
            if count > 16 * 1024 * 1024 || data.len() + count > 16 * 1024 * 1024 {
                return Err("MCP SSE event exceeds size limit".into());
            }
            let line = line.trim_end_matches(['\r', '\n']);
            if let Some(part) = line.strip_prefix("data:") {
                data.push_str(part.strip_prefix(' ').unwrap_or(part));
                data.push('\n');
            } else if line.is_empty() && !data.is_empty() {
                let event: serde_json::Value = serde_json::from_str(data.trim_end())
                    .map_err(|error| format!("Invalid MCP SSE event: {error}"))?;
                data.clear();
                if event.get("method").is_some() {
                    if event.get("id").is_some_and(|id| !id.is_null()) {
                        let reply = if let Some((runtime, handler)) = &callbacks {
                            runtime
                                .block_on(super::client::answer_request(handler.as_deref(), &event))
                        } else {
                            serde_json::json!({"jsonrpc":"2.0","id":event["id"],"error":{"code":-32601,"message":"Method not found"}})
                        };
                        post_json(
                            base_url,
                            session_id.clone(),
                            serde_json::to_vec(&reply).map_err(|error| error.to_string())?,
                            headers,
                            egress.clone(),
                            protocol_version,
                        )?;
                    } else if let Some((runtime, Some(handler))) = &callbacks
                        && let Some(method) =
                            event.get("method").and_then(serde_json::Value::as_str)
                    {
                        runtime.block_on(handler.notification(
                            method,
                            event.get("params").cloned().unwrap_or_default(),
                        ));
                    }
                } else if event.get("id") == Some(expected) {
                    found = Some(event.to_string());
                    break;
                }
            }
        }
        (
            found
                .ok_or_else(|| "MCP SSE stream ended without the requested response".to_string())?,
            "application/json".to_string(),
        )
    } else {
        let body = response
            .into_body()
            .read_to_string()
            .map_err(|e| format!("Read body error: {e}"))?;
        (body, content_type)
    };

    Ok(HttpResponse {
        status,
        session_id,
        content_type,
        body,
    })
}

impl HttpTransport {
    /// Create a transport for `base_url`, trimming any trailing slash.
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            headers: Vec::new(),
            session_id: std::sync::Mutex::new(None),
            protocol_version: std::sync::Mutex::new(super::protocol::PROTOCOL_VERSION.to_string()),
            egress: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Create a transport that shares `egress` with the pool that owns it.
    pub fn with_egress(base_url: impl Into<String>, egress: EgressSlot) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            headers: Vec::new(),
            session_id: std::sync::Mutex::new(None),
            protocol_version: std::sync::Mutex::new(super::protocol::PROTOCOL_VERSION.to_string()),
            egress,
        }
    }

    /// Send `headers` on every request.
    pub fn with_headers(mut self, headers: Vec<(String, String)>) -> Self {
        self.headers = headers;
        self
    }

    /// Install (or clear) the gate this transport asks before a request.
    pub fn set_egress(&self, gate: Option<std::sync::Arc<crate::policy::EgressGate>>) {
        if let Ok(mut slot) = self.egress.lock() {
            *slot = gate;
        }
    }

    /// The gate currently installed, if any.
    pub fn egress(&self) -> Option<std::sync::Arc<crate::policy::EgressGate>> {
        self.egress
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().cloned())
    }

    /// Post one JSON-RPC message and return the response body.
    pub async fn send(&self, msg: &serde_json::Value) -> Result<String, HttpTransportError> {
        self.send_with_handler(msg, None).await
    }

    pub(crate) async fn send_with_handler(
        &self,
        msg: &serde_json::Value,
        handler: Option<std::sync::Arc<dyn super::client::McpClientHandler>>,
    ) -> Result<String, HttpTransportError> {
        let runtime = tokio::runtime::Handle::current();
        let base_url = self.base_url.clone();
        let body = serde_json::to_vec(msg).map_err(|e| HttpTransportError::Http(e.to_string()))?;
        let session_id = self.session_id.lock().unwrap().clone();
        let headers = self.headers.clone();
        let egress = self.egress();
        let version = self.protocol_version.lock().unwrap().clone();

        let response = tokio::task::spawn_blocking(move || {
            post_json_with_handler(
                &base_url,
                session_id,
                body,
                &headers,
                egress,
                &version,
                Some((runtime, handler)),
            )
        })
        .await
        .map_err(|e| HttpTransportError::Http(format!("Join error: {e}")))?
        .map_err(HttpTransportError::Http)?;

        if let Some(sid) = response.session_id {
            *self.session_id.lock().unwrap() = Some(sid);
        }

        // The status is checked before the body is interpreted: a server that
        // fails with an SSE content type must not look like a response.
        if !(200..=299).contains(&response.status) {
            if response.body.is_empty() {
                return Err(HttpTransportError::Http(format!(
                    "HTTP {} (empty body)",
                    response.status
                )));
            }
            return Err(HttpTransportError::Http(response.body));
        }

        if response.content_type.contains("text/event-stream") {
            return response_from_events(&response.body, msg.get("id"));
        }

        Ok(response.body)
    }

    pub(crate) fn set_protocol_version(&self, version: &str) {
        *self.protocol_version.lock().unwrap() = version.to_string();
    }

    /// The current MCP session id, if any.
    pub fn session_id(&self) -> Option<String> {
        self.session_id.lock().unwrap().clone()
    }
}

/// Parse an SSE body into the JSON values it carries.
fn sse_events(text: &str) -> Vec<serde_json::Value> {
    let mut events = Vec::new();
    let mut data = String::new();
    for line in text.lines() {
        if line.is_empty() {
            push_event(&mut events, &mut data);
            continue;
        }
        if line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
            data.push('\n');
        }
    }
    push_event(&mut events, &mut data);
    events
}

/// Turn the accumulated `data:` lines into one event.
fn push_event(events: &mut Vec<serde_json::Value>, data: &mut String) {
    if data.is_empty() {
        return;
    }
    let payload = data.trim_end_matches('\n');
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) {
        events.push(value);
    }
    data.clear();
}

/// The JSON-RPC response event for `expected` in an SSE body.
fn response_from_events(
    text: &str,
    expected: Option<&serde_json::Value>,
) -> Result<String, HttpTransportError> {
    let Some(expected) = expected else {
        return Ok(String::new());
    };
    sse_events(text)
        .iter()
        .find(|event| event.get("method").is_none() && event.get("id") == Some(expected))
        .map(serde_json::Value::to_string)
        .ok_or_else(|| {
            HttpTransportError::Http(format!(
                "No JSON-RPC response for id {expected} in the SSE stream"
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serve exactly one HTTP response, then close.
    fn serve_once(response: &'static [u8]) -> (String, std::thread::JoinHandle<()>) {
        let (url, handle) = serve_once_capturing(response);
        (
            url,
            std::thread::spawn(move || {
                let _ = handle.join();
            }),
        )
    }

    /// Like [`serve_once`], but hands back the request bytes it read, so a test
    /// can prove which headers went on the wire.
    fn serve_once_capturing(response: &'static [u8]) -> (String, std::thread::JoinHandle<Vec<u8>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("local addr");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let read = stream.read(&mut chunk).unwrap_or(0);
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&request).to_string();
                let Some(split) = text.find("\r\n\r\n") else {
                    continue;
                };
                let length = text[..split]
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if request.len() >= split + 4 + length {
                    break;
                }
            }
            stream.write_all(response).expect("write response");
            request
        });
        (format!("http://{address}/mcp"), handle)
    }

    #[test]
    fn configured_headers_drop_the_protocol_names() {
        let configured = vec![
            ("Authorization".to_string(), "Bearer secret".to_string()),
            ("content-type".to_string(), "text/plain".to_string()),
            ("Mcp-Session-Id".to_string(), "stale".to_string()),
        ];
        let kept: Vec<(&str, &str)> = configured_headers(&configured).collect();
        assert_eq!(kept, vec![("Authorization", "Bearer secret")]);
    }

    #[tokio::test]
    async fn a_configured_credential_reaches_the_request() {
        let (url, handle) = serve_once_capturing(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        );
        let transport = HttpTransport::new(url).with_headers(vec![
            ("Authorization".to_string(), "Bearer secret".to_string()),
            ("Content-Type".to_string(), "text/plain".to_string()),
        ]);
        transport
            .send(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
            .await
            .expect("a response");
        let request =
            String::from_utf8_lossy(&handle.join().expect("server thread")).to_ascii_lowercase();
        assert!(
            request.contains("authorization: bearer secret"),
            "{request}"
        );
        assert!(
            !request.contains("content-type: text/plain"),
            "the protocol owns Content-Type: {request}"
        );
        assert!(
            request.contains(r#""method":"ping""#),
            "the JSON-RPC body is sent: {request:?}"
        );
    }

    /// A stream may carry notifications before the response; the response is
    /// selected by the request id it answers.
    #[test]
    fn an_sse_response_is_selected_by_request_id() {
        let body = concat!(
            ": keep-alive\n\n",
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",",
            "\"params\":{\"level\":\"info\",\"data\":\"hi\"}}\n\n",
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"tools\":[]}}\n\n",
        );
        let id = serde_json::json!(7);
        let selected = response_from_events(body, Some(&id)).expect("response event");
        let value: serde_json::Value = serde_json::from_str(&selected).expect("json");
        assert_eq!(value["id"], serde_json::json!(7));
        assert_eq!(value["result"]["tools"], serde_json::json!([]));
        assert!(response_from_events(body, Some(&serde_json::json!(8))).is_err());
    }

    /// A multi-line `data:` event is one value, and `data:` without a space
    /// is still data.
    #[test]
    fn an_sse_event_may_span_lines() {
        let body = "data: {\"jsonrpc\":\"2.0\",\ndata: \"id\":3,\"result\":{}}\n\n";
        let id = serde_json::json!(3);
        assert!(response_from_events(body, Some(&id)).is_ok());
    }

    /// A failing status is an error even when the server labels the body as
    /// an SSE stream.
    #[tokio::test]
    async fn an_error_status_wins_over_the_content_type() {
        let (url, handle) = serve_once(
            b"HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/event-stream\r\n\
              Content-Length: 24\r\nConnection: close\r\n\r\ndata: {\"error\":\"boom\"}\n\n",
        );
        let transport = HttpTransport::new(url);
        let error = transport
            .send(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
            .await
            .expect_err("500 is an error");
        handle.join().expect("server thread");
        assert!(error.to_string().contains("500"), "{error}");
    }

    #[test]
    fn post_json_returns_status_session_and_drained_body() {
        let (url, handle) = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
              Mcp-Session-Id: session-7\r\nContent-Length: 11\r\n\
              Connection: close\r\n\r\n{\"ok\":true}",
        );
        let response = post_json(
            &url,
            None,
            b"{}".to_vec(),
            &[],
            None,
            super::super::protocol::PROTOCOL_VERSION,
        )
        .expect("request succeeds");
        handle.join().expect("server thread");

        assert_eq!(response.status, 200);
        assert_eq!(response.session_id.as_deref(), Some("session-7"));
        assert_eq!(response.body, "{\"ok\":true}");
    }

    #[test]
    fn post_json_forwards_the_session_header() {
        let (url, handle) =
            serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
        let response = post_json(
            &url,
            Some("session-1".to_string()),
            b"{}".to_vec(),
            &[],
            None,
            super::super::protocol::PROTOCOL_VERSION,
        )
        .expect("request");
        handle.join().expect("server thread");
        assert_eq!(response.body, "{}");
    }

    /// A denied host opens no socket at all: the listener never accepts, so the
    /// proof is the absent connection rather than the error string.
    #[test]
    fn a_denied_egress_never_opens_a_socket() {
        use std::sync::Arc;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let address = listener.local_addr().expect("local addr");
        let policy = Arc::new(crate::policy::PolicySet::compile_baseline(
            crate::policy::PolicyData::new("/tmp/policy-probe-workspace"),
        ));
        let gate = Arc::new(crate::policy::EgressGate::new(
            policy,
            Arc::new(crate::policy::SystemResolver),
            "session",
            "preset",
            "mcp",
        ));
        let url = format!("http://{address}/mcp");
        let error = post_json(
            &url,
            None,
            b"{}".to_vec(),
            &[],
            Some(gate),
            super::super::protocol::PROTOCOL_VERSION,
        )
        .expect_err("the empty allowlist denies 127.0.0.1");
        assert!(
            error.contains("egress-not-allowlisted"),
            "the refusal names the rule: {error}"
        );
        match listener.accept() {
            Err(error) => assert_eq!(
                error.kind(),
                std::io::ErrorKind::WouldBlock,
                "the listener must have no pending connection"
            ),
            Ok(_) => panic!("a socket was opened despite the denial"),
        }
    }

    /// The positive half: an allowlisted address is connected and the request
    /// really reaches the server.
    #[test]
    fn an_allowlisted_address_receives_the_request() {
        use std::sync::Arc;

        let (url, handle) = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
              Content-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
        );
        let policy = Arc::new(crate::policy::PolicySet::compile_baseline(
            crate::policy::PolicyData::new("/tmp/policy-probe-workspace")
                .with_egress_allowlist(["127.0.0.1".to_string()]),
        ));
        let gate = Arc::new(crate::policy::EgressGate::new(
            policy,
            Arc::new(crate::policy::SystemResolver),
            "session",
            "preset",
            "mcp",
        ));
        let response = post_json(
            &url,
            None,
            b"{}".to_vec(),
            &[],
            Some(gate),
            super::super::protocol::PROTOCOL_VERSION,
        )
        .expect("an allowlisted address connects");
        handle.join().expect("server thread");
        assert_eq!(response.body, "{\"ok\":true}");
    }

    /// The MCP transport specification requires the protocol version on HTTP
    /// requests, alongside the dual accept type.
    #[test]
    fn the_protocol_version_header_is_sent() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("local addr");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buffer = [0u8; 4096];
            let read = std::io::Read::read(&mut stream, &mut buffer).expect("read");
            let request = String::from_utf8_lossy(&buffer[..read]).to_string();
            std::io::Write::write_all(
                &mut stream,
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            )
            .expect("write");
            request
        });
        let url = format!("http://{address}/mcp");
        post_json(
            &url,
            None,
            b"{}".to_vec(),
            &[],
            None,
            super::super::protocol::PROTOCOL_VERSION,
        )
        .expect("request");
        let request = handle.join().expect("server thread").to_ascii_lowercase();
        assert!(
            request.contains(&format!(
                "mcp-protocol-version: {}",
                super::super::protocol::PROTOCOL_VERSION
            )),
            "{request}"
        );
        assert!(
            request.contains("accept: application/json, text/event-stream"),
            "{request}"
        );
    }

    #[test]
    fn the_sse_body_is_parsed_as_one_message() {
        let body = "event: message\ndata: {\"id\":1,\"result\":{\"a\":1}}\n\n";
        let id = serde_json::json!(1);
        assert_eq!(
            response_from_events(body, Some(&id)).expect("data block"),
            "{\"id\":1,\"result\":{\"a\":1}}"
        );
        assert!(response_from_events("event: ping\n", Some(&id)).is_err());
    }
}
