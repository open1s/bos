//! The ACP stdio transport.
//!
//! An ACP Agent runs as a child process of the IDE: the peer writes JSON-RPC
//! frames to this process's stdin and reads answers from its stdout. Two rules
//! follow from that and this module enforces both:
//!
//! - **stdout carries frames and nothing else.** Every diagnostic goes to the
//!   log file (see [`super::serve`]), because one stray `println!` would be
//!   parsed as a frame and break the connection.
//! - **One writer.** [`Peer`] owns the output half so notifications, responses
//!   and adapter-initiated requests (the permission bridge) can never
//!   interleave inside a frame.
//!
//! Reading happens on its own thread and is merged with the Host's frame stream
//! into one [`Inbox`], which is what lets the server loop stay single-threaded:
//! it owns the turn state and needs no locks.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::mpsc::{Receiver, Sender};

use serde_json::Value;

use crate::runtime::contract::ServerFrame;

use super::jsonrpc::{self, FrameReader, Id, Message, PARSE_ERROR, RpcError};

/// The largest frame this adapter accepts from a peer when nothing says more.
///
/// A prompt without pictures is text, so a megabyte is generous; the bound
/// exists because the peer is another program and an unbounded line would be an
/// out-of-memory write. An oversized line is refused and drained, so the next
/// frame is still readable. The Agent role raises this to what its Host will
/// read (see [`super::server::prompt_frame_limit`]): a prompt this adapter
/// accepts has to fit in one Host frame, and a prompt the Host accepts has to
/// fit here.
pub(crate) const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// Everything the server loop reacts to.
#[derive(Debug)]
pub(crate) enum Inbox {
    /// One well-formed JSON-RPC message from the peer.
    Message(Message),
    /// A frame that was not a JSON-RPC message, with the id worth answering.
    Malformed {
        /// The id the peer can correlate a failure with, when it sent one.
        id: Option<Id>,
        /// The typed failure.
        error: RpcError,
    },
    /// The peer closed its side: the IDE is done with this Agent.
    PeerClosed,
    /// One non-durable frame from the Runtime Host.
    Host(Box<ServerFrame>),
    /// The Host connection ended, so no further frame will arrive.
    HostClosed,
}

/// The single writer of the connection.
pub(crate) struct Peer<W: Write> {
    writer: W,
}

impl<W: Write> Peer<W> {
    /// Wrap the output half.
    pub(crate) fn new(writer: W) -> Self {
        Self { writer }
    }

    /// Write one frame.
    pub(crate) fn write(&mut self, value: &Value) -> io::Result<()> {
        jsonrpc::write_frame(&mut self.writer, value)
    }

    /// Answer a request with a result.
    pub(crate) fn result(&mut self, id: &Id, result: Value) -> io::Result<()> {
        self.write(&jsonrpc::success(id, result))
    }

    /// Answer a request, or a frame that carried an id, with a failure.
    pub(crate) fn error(&mut self, id: Option<&Id>, error: &RpcError) -> io::Result<()> {
        self.write(&jsonrpc::failure(id, error))
    }

    /// Send a notification.
    pub(crate) fn notify(&mut self, method: &str, params: Value) -> io::Result<()> {
        self.write(&jsonrpc::notification(method, params))
    }

    /// Send a request the peer must answer.
    pub(crate) fn request(&mut self, id: &Id, method: &str, params: Value) -> io::Result<()> {
        self.write(&jsonrpc::request(id, method, params))
    }
}

/// Read peer frames on a thread of its own and hand them to the inbox.
///
/// The thread ends when the peer closes stdin or when the inbox is gone, so a
/// stopped server never leaves a reader blocked on a socket it will not read.
pub(crate) fn spawn_peer_reader<R>(reader: R, inbox: Sender<Inbox>, max_frame_bytes: usize)
where
    R: Read + Send + 'static,
{
    let spawned = std::thread::Builder::new()
        .name("bsh-acp-reader".to_string())
        .spawn(move || read_frames(BufReader::new(reader), inbox, max_frame_bytes));
    if let Err(error) = spawned {
        log::error!("cannot start the ACP reader thread: {error}");
    }
}

/// The reader thread's body, also callable directly by a test.
pub(crate) fn read_frames<R: BufRead>(reader: R, inbox: Sender<Inbox>, max_frame_bytes: usize) {
    let mut frames = FrameReader::new(reader, max_frame_bytes);
    loop {
        let item = match frames.next_frame() {
            Ok(Some(bytes)) => decode_frame(&bytes),
            // An oversized or unreadable line is reported and the reader keeps
            // its place in the stream: one bad frame must not end a session.
            Ok(None) => {
                let _ = inbox.send(Inbox::PeerClosed);
                return;
            }
            Err(error) => Inbox::Malformed {
                id: None,
                error: RpcError::new(PARSE_ERROR, error.to_string()),
            },
        };
        if inbox.send(item).is_err() {
            return;
        }
    }
}

/// Classify one raw frame.
fn decode_frame(bytes: &[u8]) -> Inbox {
    let value: Value = match serde_json::from_slice(bytes) {
        Ok(value) => value,
        Err(error) => {
            return Inbox::Malformed {
                id: None,
                error: RpcError::new(PARSE_ERROR, format!("the frame is not JSON: {error}")),
            };
        }
    };
    match jsonrpc::classify(&value) {
        Ok(message) => Inbox::Message(message),
        Err(error) => Inbox::Malformed {
            id: jsonrpc::id_of(&value),
            error,
        },
    }
}

/// Forward the Host's frame stream into the same inbox.
pub(crate) fn spawn_host_forwarder(frames: Receiver<ServerFrame>, inbox: Sender<Inbox>) {
    let spawned = std::thread::Builder::new()
        .name("bsh-acp-host".to_string())
        .spawn(move || {
            while let Ok(frame) = frames.recv() {
                if inbox.send(Inbox::Host(Box::new(frame))).is_err() {
                    return;
                }
            }
            let _ = inbox.send(Inbox::HostClosed);
        });
    if let Err(error) = spawned {
        log::error!("cannot start the ACP host forwarder thread: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::mpsc::channel;

    #[test]
    fn a_scripted_peer_produces_messages_then_a_close() {
        let script = br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}
not json
{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"x"}}
"#;
        let (tx, rx) = channel();
        read_frames(Cursor::new(script.to_vec()), tx, MAX_FRAME_BYTES);
        let items: Vec<Inbox> = rx.iter().collect();
        assert_eq!(items.len(), 4);
        assert!(matches!(items[0], Inbox::Message(Message::Request { .. })));
        assert!(matches!(
            items[1],
            Inbox::Malformed {
                id: None,
                error: RpcError {
                    code: PARSE_ERROR,
                    ..
                }
            }
        ));
        assert!(matches!(
            items[2],
            Inbox::Message(Message::Notification { .. })
        ));
        assert!(matches!(items[3], Inbox::PeerClosed));
    }

    #[test]
    fn the_peer_writes_one_frame_per_line() {
        let mut out = Vec::new();
        {
            let mut peer = Peer::new(&mut out);
            peer.notify("session/update", serde_json::json!({"a": 1}))
                .expect("write");
            peer.error(Some(&Id::Number(4)), &RpcError::new(1, "bad"))
                .expect("write");
        }
        let text = String::from_utf8(out).expect("utf-8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            serde_json::from_str::<Value>(lines[0]).expect("json")["method"],
            "session/update"
        );
        assert_eq!(
            serde_json::from_str::<Value>(lines[1]).expect("json")["id"],
            4
        );
    }
}
