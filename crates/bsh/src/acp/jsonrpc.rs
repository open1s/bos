//! JSON-RPC 2.0 framing for the ACP stdio transport.
//!
//! ACP frames are newline-delimited JSON-RPC 2.0 messages: one object per line,
//! requests and responses correlated by `id`, notifications carrying none. This
//! module owns only that envelope - message classification, error codes and a
//! bounded line reader - so the v1 method shapes stay in [`super::protocol::v1`]
//! and the transport in [`super::transport`].
//!
//! Bounds matter here: the peer is untrusted, so one frame has a maximum size
//! and an oversized line is drained and refused instead of being buffered until
//! the process runs out of memory.

use std::io::{self, BufRead, Write};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The only JSON-RPC version this adapter speaks.
pub(crate) const JSONRPC_VERSION: &str = "2.0";

/// The payload was not valid JSON.
pub(crate) const PARSE_ERROR: i64 = -32700;
/// The message was valid JSON but not a JSON-RPC request, notification or
/// response.
pub(crate) const INVALID_REQUEST: i64 = -32600;
/// The method is not part of the negotiated profile.
pub(crate) const METHOD_NOT_FOUND: i64 = -32601;
/// The params do not match the method's shape.
pub(crate) const INVALID_PARAMS: i64 = -32602;
/// The adapter failed internally while handling a well-formed request.
pub(crate) const INTERNAL_ERROR: i64 = -32603;
/// A well-formed request the adapter refuses; `data.code` carries the typed
/// reason (`conflict`, `not_found`, `unauthorized`, `unsupported`, ...).
pub(crate) const REFUSED: i64 = -32000;

/// A JSON-RPC message identity.
///
/// The protocol allows a number or a string; the adapter echoes whichever the
/// peer sent, so a client cannot lose its correlation by choosing one form.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum Id {
    /// Numeric id.
    Number(i64),
    /// String id.
    Text(String),
}

impl Id {
    /// A stable map key for the pending-request table.
    pub(crate) fn key(&self) -> String {
        match self {
            Self::Number(number) => format!("n:{number}"),
            Self::Text(text) => format!("s:{text}"),
        }
    }
}

impl std::fmt::Display for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Number(number) => write!(f, "{number}"),
            Self::Text(text) => write!(f, "{text}"),
        }
    }
}

/// One classified incoming message.
#[derive(Debug, Clone)]
pub(crate) enum Message {
    /// A request the adapter must answer.
    Request {
        /// Correlation id to echo.
        id: Id,
        /// Method name.
        method: String,
        /// Params; `Value::Null` when the peer sent none.
        params: Value,
    },
    /// A request that takes no answer (ACP's `session/cancel`, updates).
    Notification {
        /// Method name.
        method: String,
        /// Params; `Value::Null` when the peer sent none.
        params: Value,
    },
    /// An answer to a request the adapter sent (the permission bridge).
    Response {
        /// Correlation id the adapter chose.
        id: Id,
        /// Result payload, when the answer succeeded.
        result: Option<Value>,
        /// Error payload, when it failed.
        error: Option<Value>,
    },
}

/// A JSON-RPC error object, carried inside a failure response.
#[derive(Debug, Clone)]
pub(crate) struct RpcError {
    /// JSON-RPC error code.
    pub(crate) code: i64,
    /// Human-readable detail safe to show a client.
    pub(crate) message: String,
    /// Optional typed detail (`{ "code": "conflict", ... }`).
    pub(crate) data: Option<Value>,
}

impl RpcError {
    /// Build one error.
    pub(crate) fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// Attach typed detail.
    pub(crate) fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

/// Classify one decoded JSON value into a JSON-RPC message.
///
/// Unknown top-level members are ignored, which is what lets a newer peer add
/// fields inside a request without this adapter refusing the whole frame.
pub(crate) fn classify(value: &Value) -> Result<Message, RpcError> {
    let Some(object) = value.as_object() else {
        return Err(RpcError::new(
            INVALID_REQUEST,
            "a JSON-RPC message must be an object",
        ));
    };
    match object.get("jsonrpc").and_then(Value::as_str) {
        Some(JSONRPC_VERSION) => {}
        _ => {
            return Err(RpcError::new(
                INVALID_REQUEST,
                "a JSON-RPC message must carry \"jsonrpc\": \"2.0\"",
            ));
        }
    }
    let id = match object.get("id") {
        None | Some(Value::Null) => None,
        Some(raw) => Some(
            serde_json::from_value::<Id>(raw.clone())
                .map_err(|_| RpcError::new(INVALID_REQUEST, "id must be a number or a string"))?,
        ),
    };
    if let Some(method) = object.get("method") {
        let Some(method) = method.as_str() else {
            return Err(RpcError::new(INVALID_REQUEST, "method must be a string"));
        };
        let params = object.get("params").cloned().unwrap_or(Value::Null);
        return Ok(match id {
            Some(id) => Message::Request {
                id,
                method: method.to_string(),
                params,
            },
            None => Message::Notification {
                method: method.to_string(),
                params,
            },
        });
    }
    let has_result = object.contains_key("result");
    if object.contains_key("error") || has_result {
        let Some(id) = id else {
            return Err(RpcError::new(
                INVALID_REQUEST,
                "a JSON-RPC response must carry an id",
            ));
        };
        if object.contains_key("error") && has_result {
            return Err(RpcError::new(
                INVALID_REQUEST,
                "a JSON-RPC response carries either result or error, never both",
            ));
        }
        return Ok(Message::Response {
            id,
            result: object.get("result").cloned(),
            error: object.get("error").cloned(),
        });
    }
    Err(RpcError::new(
        INVALID_REQUEST,
        "a JSON-RPC message carries method, result or error",
    ))
}

/// The id of a malformed message, when it has one worth answering.
///
/// A frame that is not JSON-RPC at all is answered with `id: null`, as the
/// specification requires; a request-shaped frame with a bad member keeps its
/// own id so the peer can fail the right call.
pub(crate) fn id_of(value: &Value) -> Option<Id> {
    value
        .get("id")
        .cloned()
        .and_then(|raw| serde_json::from_value::<Id>(raw).ok())
}

/// A successful response frame.
pub(crate) fn success(id: &Id, result: Value) -> Value {
    serde_json::json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "result": result,
    })
}

/// A failure response frame. `id` is `None` for a frame that could not be
/// attributed, which the specification spells as a null id.
pub(crate) fn failure(id: Option<&Id>, error: &RpcError) -> Value {
    let mut body = serde_json::json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "error": {
            "code": error.code,
            "message": error.message,
        },
    });
    if let Some(data) = &error.data
        && let Some(slot) = body.get_mut("error").and_then(Value::as_object_mut)
    {
        slot.insert("data".to_string(), data.clone());
    }
    body
}

/// A notification frame.
pub(crate) fn notification(method: &str, params: Value) -> Value {
    serde_json::json!({
        "jsonrpc": JSONRPC_VERSION,
        "method": method,
        "params": params,
    })
}

/// A request frame the adapter sends to the peer.
pub(crate) fn request(id: &Id, method: &str, params: Value) -> Value {
    serde_json::json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "method": method,
        "params": params,
    })
}

/// Write one frame as a single line and flush it.
///
/// The transport keeps exactly one writer, so frames cannot interleave; this
/// function only spells the framing rule.
pub(crate) fn write_frame(writer: &mut impl Write, value: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    writer.write_all(&bytes)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

/// A bounded reader of newline-delimited frames.
pub(crate) struct FrameReader<R> {
    inner: R,
    max_frame_bytes: usize,
    buffer: Vec<u8>,
}

/// The refusal for a line past the frame bound.
fn oversized(length: usize, max_frame_bytes: usize) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("frame of at least {length} bytes exceeds the {max_frame_bytes} byte limit"),
    )
}

impl<R: BufRead> FrameReader<R> {
    /// Read frames from `inner`, refusing any line longer than `max_frame_bytes`.
    pub(crate) fn new(inner: R, max_frame_bytes: usize) -> Self {
        Self {
            inner,
            max_frame_bytes,
            buffer: Vec::new(),
        }
    }

    /// The next frame, or `None` at a clean end of input.
    ///
    /// An oversized line is consumed to its newline and reported as
    /// [`io::ErrorKind::InvalidData`], so the reader stays synchronized with
    /// the peer instead of feeding half a frame to the next call.
    pub(crate) fn next_frame(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            self.buffer.clear();
            loop {
                let available = self.inner.fill_buf()?;
                if available.is_empty() {
                    if self.buffer.is_empty() {
                        return Ok(None);
                    }
                    break;
                }
                if let Some(newline) = available.iter().position(|byte| *byte == b'\n') {
                    self.buffer.extend_from_slice(&available[..newline]);
                    self.inner.consume(newline + 1);
                    // The whole line is consumed either way, so refusing it here
                    // needs no drain - but it must be refused here too: a reader
                    // that hands out a long buffer would otherwise never see the
                    // bound below.
                    if self.buffer.len() > self.max_frame_bytes {
                        return Err(oversized(self.buffer.len(), self.max_frame_bytes));
                    }
                    break;
                }
                let len = available.len();
                self.buffer.extend_from_slice(available);
                self.inner.consume(len);
                if self.buffer.len() > self.max_frame_bytes {
                    let overflow = self.buffer.len();
                    self.drain_line()?;
                    return Err(oversized(overflow, self.max_frame_bytes));
                }
            }
            if self.buffer.last() == Some(&b'\r') {
                self.buffer.pop();
            }
            if self.buffer.is_empty() {
                // An empty line carries no message; the peer may pad, and
                // skipping keeps one stray newline from ending the session. The
                // skip loops rather than recursing, because padding is the
                // peer's to choose: a megabyte of blank lines would otherwise
                // recurse until the stack is gone.
                continue;
            }
            return Ok(Some(std::mem::take(&mut self.buffer)));
        }
    }

    /// Discard the rest of an oversized line.
    fn drain_line(&mut self) -> io::Result<()> {
        loop {
            let available = self.inner.fill_buf()?;
            if available.is_empty() {
                return Ok(());
            }
            match available.iter().position(|byte| *byte == b'\n') {
                Some(newline) => {
                    self.inner.consume(newline + 1);
                    return Ok(());
                }
                None => {
                    let len = available.len();
                    self.inner.consume(len);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn classifies_request_notification_and_response() {
        let request = serde_json::json!({
            "jsonrpc": "2.0", "id": 7, "method": "initialize", "params": {"protocolVersion": 1}
        });
        match classify(&request).expect("request") {
            Message::Request { id, method, params } => {
                assert_eq!(id, Id::Number(7));
                assert_eq!(method, "initialize");
                assert_eq!(params["protocolVersion"], 1);
            }
            other => panic!("expected request, got {other:?}"),
        }

        let notification = serde_json::json!({
            "jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "s"}
        });
        assert!(matches!(
            classify(&notification).expect("notification"),
            Message::Notification { .. }
        ));

        let response = serde_json::json!({
            "jsonrpc": "2.0", "id": "p-1", "result": {"outcome": {"outcome": "cancelled"}}
        });
        match classify(&response).expect("response") {
            Message::Response { id, result, error } => {
                assert_eq!(id, Id::Text("p-1".to_string()));
                assert!(result.is_some());
                assert!(error.is_none());
            }
            other => panic!("expected response, got {other:?}"),
        }
    }

    #[test]
    fn refuses_a_frame_that_is_not_json_rpc() {
        for value in [
            serde_json::json!([]),
            serde_json::json!({"id": 1, "method": "initialize"}),
            serde_json::json!({"jsonrpc": "1.0", "id": 1, "method": "x"}),
            serde_json::json!({"jsonrpc": "2.0", "id": 1}),
            serde_json::json!({"jsonrpc": "2.0", "result": {}}),
        ] {
            let error = classify(&value).expect_err("refused");
            assert_eq!(error.code, INVALID_REQUEST, "{value}");
        }
    }

    #[test]
    fn an_error_frame_keeps_its_code_and_data() {
        let frame = failure(
            Some(&Id::Number(2)),
            &RpcError::new(REFUSED, "busy").with_data(serde_json::json!({"code": "conflict"})),
        );
        assert_eq!(frame["id"], 2);
        assert_eq!(frame["error"]["code"], REFUSED);
        assert_eq!(frame["error"]["data"]["code"], "conflict");
    }

    #[test]
    fn a_parse_failure_answers_with_a_null_id() {
        let frame = failure(None, &RpcError::new(PARSE_ERROR, "not json"));
        assert!(frame["id"].is_null());
        assert_eq!(frame["error"]["code"], PARSE_ERROR);
    }

    #[test]
    fn reads_frames_and_skips_blank_lines() {
        let input = Cursor::new(b"{\"a\":1}\n\n{\"b\":2}\r\n{\"c\":3}".to_vec());
        let mut reader = FrameReader::new(input, 1024);
        assert_eq!(
            reader.next_frame().expect("frame").as_deref(),
            Some(&b"{\"a\":1}"[..])
        );
        assert_eq!(
            reader.next_frame().expect("frame").as_deref(),
            Some(&b"{\"b\":2}"[..])
        );
        assert_eq!(
            reader.next_frame().expect("frame").as_deref(),
            Some(&b"{\"c\":3}"[..])
        );
        assert!(reader.next_frame().expect("eof").is_none());
    }

    #[test]
    fn a_peer_that_pads_with_blank_lines_still_reaches_its_frame() {
        // The skip loops instead of recursing: a megabyte of padding is the
        // peer's to send, and a recursive skip would end this process on the
        // stack rather than on the frame.
        let mut input = vec![b'\n'; 200_000];
        input.extend_from_slice(b"{\"ok\":true}\n");
        let mut reader = FrameReader::new(Cursor::new(input), 1024);
        assert_eq!(
            reader.next_frame().expect("frame").as_deref(),
            Some(&b"{\"ok\":true}"[..])
        );
    }

    #[test]
    fn an_oversized_line_is_refused_and_drained() {
        // The refused line is 20 bytes and the frame after it is 11, so the
        // bound has to sit between them: the point of the test is that the
        // reader recovers, not that every line is small.
        let input = Cursor::new(b"12345678901234567890\n{\"ok\":true}\n".to_vec());
        let mut reader = FrameReader::new(input, 12);
        let error = reader.next_frame().expect_err("too large");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            reader.next_frame().expect("next frame").as_deref(),
            Some(&b"{\"ok\":true}"[..]),
            "the reader resynchronizes after the refused line"
        );
    }
}
