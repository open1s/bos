//! The ACP Client's tests: the handshake, its refusals, and one real process.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use serde_json::{Value, json};

use super::*;
use crate::acp::jsonrpc::{self, RpcError};

/// A channel that replays `frames` as if the Agent had sent them, then closes.
fn scripted(frames: Vec<Value>) -> Receiver<Inbox> {
    let (sender, inbox) = channel();
    for frame in frames {
        let message = jsonrpc::classify(&frame).expect("a well-formed frame");
        let _ = sender.send(Inbox::Message(message));
    }
    drop(sender);
    inbox
}

/// A channel whose sender is held, so the receiver blocks instead of closing -
/// the shape of an Agent that is running but silent.
fn silent() -> (std::sync::mpsc::Sender<Inbox>, Receiver<Inbox>) {
    channel()
}

/// A well-formed answer to this Client's `initialize`.
fn answer(result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": 1, "result": result })
}

/// What a phase-1 Agent answers.
fn initialize_result() -> Value {
    json!({
        "protocolVersion": 1,
        "agentCapabilities": { "loadSession": true, "promptCapabilities": { "image": true } },
        "agentInfo": { "name": "other-agent", "title": "Other", "version": "9.9.9" },
        "authMethods": [{ "id": "token" }]
    })
}

/// Run the handshake against a scripted peer, returning what was written and
/// what came of it.
fn handshake(frames: Vec<Value>) -> (Vec<u8>, Result<Negotiated, ConnectError>) {
    let mut written = Vec::new();
    let mut peer = Peer::new(&mut written);
    let outcome = negotiate(&mut peer, &scripted(frames), Duration::from_millis(250));
    (written, outcome)
}

#[test]
fn the_handshake_offers_nothing_and_records_what_the_agent_answers() {
    let (written, outcome) = handshake(vec![answer(initialize_result())]);
    let negotiated = outcome.expect("a version-1 answer is accepted");
    assert_eq!(negotiated.protocol_version, 1);
    assert_eq!(
        negotiated.agent.as_ref().map(|agent| agent.name.as_str()),
        Some("other-agent")
    );
    assert_eq!(negotiated.capabilities["loadSession"], json!(true));
    assert_eq!(
        negotiated.auth_methods.len(),
        1,
        "the login methods are recorded, not judged"
    );

    // What went out: one initialize request that advertises NO client
    // capability, so the Agent knows there is no callback to make.
    let frame: Value = serde_json::from_slice(&written).expect("the request is one JSON frame");
    assert_eq!(frame["jsonrpc"], json!("2.0"));
    assert_eq!(frame["id"], json!(1));
    assert_eq!(frame["method"], json!("initialize"));
    assert_eq!(frame["params"]["protocolVersion"], json!(1));
    assert_eq!(
        frame["params"]["clientCapabilities"],
        json!({}),
        "phase 1 advertises no filesystem or terminal capability"
    );
    assert_eq!(frame["params"]["clientInfo"]["name"], json!("bsh"));
}

#[test]
fn a_notification_before_the_answer_does_not_end_the_handshake() {
    let (_, outcome) = handshake(vec![
        json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionUpdate": "agent_message_chunk" } }),
        answer(initialize_result()),
    ]);
    assert!(
        outcome.is_ok(),
        "an Agent may start talking before it answers: {:?}",
        outcome.err()
    );
}

#[test]
fn another_protocol_version_is_refused() {
    let mut result = initialize_result();
    result["protocolVersion"] = json!(2);
    let (_, outcome) = handshake(vec![answer(result)]);
    match outcome {
        Err(ConnectError::Protocol(detail)) => assert!(
            detail.contains("version 2"),
            "the refusal names the version the agent offered: {detail}"
        ),
        other => panic!("version 2 must be refused, got {other:?}"),
    }
}

#[test]
fn an_answer_without_a_version_is_refused() {
    let (_, outcome) = handshake(vec![answer(
        json!({ "agentInfo": { "name": "x", "version": "1" } }),
    )]);
    match outcome {
        Err(ConnectError::Protocol(detail)) => assert!(
            detail.contains("protocolVersion"),
            "the missing member is named: {detail}"
        ),
        other => panic!("a version is required, got {other:?}"),
    }
}

#[test]
fn an_error_answer_is_reported_as_a_refusal() {
    let (_, outcome) = handshake(vec![json!({
        "jsonrpc": "2.0",
        "id": 1,
        "error": { "code": -32602, "message": "unsupported version" }
    })]);
    match outcome {
        Err(ConnectError::Refused(RpcError { code, message, .. })) => {
            assert_eq!(code, -32602, "the agent's own code is preserved");
            assert!(message.contains("unsupported version"));
        }
        other => panic!("an error answer is a refusal, got {other:?}"),
    }
}

#[test]
fn a_request_before_the_version_is_agreed_is_refused() {
    // BSH advertises no filesystem or terminal capability (RFC §9.3), so an
    // Agent calling back before the handshake is a peer that ignored them.
    let (_, outcome) = handshake(vec![json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "fs/read_text_file",
        "params": { "path": "/etc/passwd" }
    })]);
    match outcome {
        Err(ConnectError::Protocol(detail)) => assert!(
            detail.contains("before the version was negotiated"),
            "{detail}"
        ),
        other => panic!("a request is refused, got {other:?}"),
    }
}

#[test]
fn an_answer_to_another_request_is_refused() {
    let (_, outcome) = handshake(vec![json!({
        "jsonrpc": "2.0",
        "id": 7,
        "result": initialize_result()
    })]);
    match outcome {
        Err(ConnectError::Protocol(detail)) => {
            assert!(detail.contains("initialize was outstanding"), "{detail}")
        }
        other => panic!("a misdirected answer is refused, got {other:?}"),
    }
}

#[test]
fn a_silent_agent_times_out() {
    let mut written = Vec::new();
    let mut peer = Peer::new(&mut written);
    let (_sender, inbox) = silent();
    let outcome = negotiate(&mut peer, &inbox, Duration::from_millis(30));
    assert!(
        matches!(outcome, Err(ConnectError::Timeout)),
        "silence is a timeout, not a hang: {outcome:?}"
    );
}

#[test]
fn a_peer_that_closed_its_output_is_reported() {
    let (sender, inbox) = channel();
    // No sender left behind: this is an Agent that stopped answering and closed
    // its stream, which is a different fact from an Agent that is still running.
    drop(sender);
    let mut written = Vec::new();
    let mut peer = Peer::new(&mut written);
    let outcome = negotiate(&mut peer, &inbox, Duration::from_millis(250));
    assert!(
        matches!(outcome, Err(ConnectError::PeerClosed)),
        "a closed stream is not a silent one: {outcome:?}"
    );
}

#[test]
fn a_malformed_frame_is_refused() {
    let (sender, inbox) = channel();
    let _ = sender.send(Inbox::Malformed {
        id: None,
        error: RpcError::new(jsonrpc::PARSE_ERROR, "not json"),
    });
    let mut written = Vec::new();
    let mut peer = Peer::new(&mut written);
    let outcome = negotiate(&mut peer, &inbox, Duration::from_millis(250));
    match outcome {
        Err(ConnectError::Protocol(detail)) => assert!(detail.contains("malformed"), "{detail}"),
        other => panic!("a malformed frame is a protocol failure, got {other:?}"),
    }
}

// ------------------------------------------------------------------
// Real processes. These start something, so each one is gated on the
// program it needs existing: a machine without python3 or cat skips the
// case rather than failing it.
// ------------------------------------------------------------------

/// A Python 3 interpreter, as an absolute path (the launch policy refuses a
/// bare name, and rightly).
fn python3() -> Option<PathBuf> {
    [
        "/usr/bin/python3",
        "/usr/local/bin/python3",
        "/opt/homebrew/bin/python3",
    ]
    .into_iter()
    .map(PathBuf::from)
    .find(|path| path.is_file())
}

/// A second real executable for the "not an agent" case.
fn not_an_agent() -> Option<PathBuf> {
    ["/bin/cat", "/usr/bin/cat"]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
}

/// A minimal ACP Agent: it answers `initialize` with phase-1 facts, serves one
/// session whose turn asks for a permission and streams one answer, and exits
/// when its input closes.
const FAKE_AGENT: &str = r#"
import json, sys

def send(frame):
    sys.stdout.write(json.dumps(frame) + "\n")
    sys.stdout.flush()

def main():
    while True:
        line = sys.stdin.readline()
        if not line:
            return
        line = line.strip()
        if not line:
            continue
        frame = json.loads(line)
        method = frame.get("method")
        if method == "initialize":
            send({
                "jsonrpc": "2.0",
                "id": frame["id"],
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": {"loadSession": False},
                    "agentInfo": {"name": "fake-agent", "version": "0.1.0"},
                    "authMethods": [],
                },
            })
        elif method == "session/new":
            send({"jsonrpc": "2.0", "id": frame["id"], "result": {"sessionId": "s-1"}})
        elif method == "session/prompt":
            sid = frame["params"]["sessionId"]
            send({
                "jsonrpc": "2.0",
                "id": "perm-1",
                "method": "session/request_permission",
                "params": {
                    "sessionId": sid,
                    "toolCall": {"toolCallId": "call-1", "title": "Write a file"},
                    "options": [],
                },
            })
            answer = sys.stdin.readline()
            outcome = "silence"
            if answer.strip():
                outcome = json.loads(answer).get("result", {}).get("outcome", {}).get("outcome", "none")
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {"sessionId": sid, "update": {"sessionUpdate": "tool_call", "toolCallId": "call-1"}},
            })
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "permission " + outcome},
                    },
                },
            })
            send({"jsonrpc": "2.0", "id": frame["id"], "result": {"stopReason": "end_turn"}})

main()
"#;

/// Prepare and approve one launch of `spec`, the way a caller has to.
fn approved(spec: crate::acp::launch::AgentSpec) -> PreparedLaunch {
    let prepared = PreparedLaunch::inspect(spec, &std::env::current_dir().unwrap())
        .expect("the declaration passes the policy");
    let digest = prepared.digest().to_string();
    prepared.approve(&digest).expect("the approval names it")
}

#[test]
fn a_real_agent_process_negotiates_and_is_stopped() {
    let Some(python) = python3() else {
        return;
    };
    let directory = tempfile::tempdir().expect("a scratch directory");
    let script = directory.path().join("fake_agent.py");
    std::fs::write(&script, FAKE_AGENT).expect("write the fake agent");
    let prepared = approved(crate::acp::launch::AgentSpec {
        name: "fake".to_string(),
        program: python,
        args: vec![script.to_string_lossy().into_owned()],
        env: BTreeMap::new(),
        cwd: Some(directory.path().to_path_buf()),
    });
    let connection = Connection::start(prepared).expect("the fake agent negotiates");
    let negotiated = connection.negotiated();
    assert_eq!(negotiated.protocol_version, 1);
    assert_eq!(
        negotiated.agent.as_ref().map(|agent| agent.name.as_str()),
        Some("fake-agent"),
        "the Agent's own identity reaches the caller"
    );
    assert_eq!(negotiated.capabilities["loadSession"], json!(false));
    assert!(connection.pid() > 0, "a real process ran");
    // Closing the input is the protocol's own goodbye: the fake agent's loop
    // ends, and the Client reaps it instead of killing it.
    connection.close();
}

#[test]
fn a_program_that_is_not_an_agent_is_refused() {
    let Some(cat) = not_an_agent() else {
        return;
    };
    let prepared = approved(crate::acp::launch::AgentSpec {
        name: "cat".to_string(),
        program: cat,
        args: Vec::new(),
        env: BTreeMap::new(),
        cwd: None,
    });
    // `cat` echoes the initialize request back. That is a REQUEST, not an
    // answer, so the handshake is refused and the child is stopped rather than
    // left running with nobody reading it.
    match Connection::start(prepared) {
        Err(ConnectError::Protocol(detail)) => assert!(
            detail.contains("before the version was negotiated"),
            "{detail}"
        ),
        Err(other) => panic!("a program that is not an agent must be refused: {other}"),
        Ok(connection) => panic!(
            "a program that is not an agent must be refused; the handshake with pid {} was accepted",
            connection.pid()
        ),
    }
}

// ------------------------------------------------------------------
// `bsh acp connect`, driven without a terminal.
// ------------------------------------------------------------------

#[test]
fn connect_help_is_a_success_and_an_unknown_flag_is_a_usage_error() {
    assert_eq!(connect_main(&["--help".to_string()]), 0);
    assert_eq!(connect_main(&["--bogus".to_string()]), 2);
    assert_eq!(
        connect_main(&["--env".to_string(), "NO_EQUALS".to_string()]),
        2,
        "an environment value without '=' is a usage error"
    );
    assert_eq!(
        connect_main(&["--program".to_string()]),
        2,
        "a flag without its value is a usage error"
    );
}

#[test]
fn connect_refuses_a_program_the_policy_will_not_launch() {
    assert_eq!(
        connect_main(&[
            "--program".to_string(),
            "agent".to_string(),
            "--check".to_string()
        ]),
        1,
        "a bare name is refused, not resolved"
    );
    assert_eq!(
        connect_main(&[
            "--program".to_string(),
            "/nonexistent/bsh-agent".to_string(),
            "--check".to_string()
        ]),
        1
    );
}

#[test]
fn connect_refuses_to_launch_without_an_approval() {
    let program = std::env::current_exe()
        .expect("the test binary")
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        connect_main(&["--program".to_string(), program, "--check".to_string()]),
        0,
        "checking a valid launch is a success and starts nothing"
    );
    let program = std::env::current_exe()
        .expect("the test binary")
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        connect_main(&["--program".to_string(), program]),
        1,
        "without --digest nothing is started"
    );
}

#[test]
fn connect_launches_the_agent_whose_digest_was_approved() {
    let Some(python) = python3() else {
        return;
    };
    let directory = tempfile::tempdir().expect("a scratch directory");
    let script = directory.path().join("fake_agent.py");
    std::fs::write(&script, FAKE_AGENT).expect("write the fake agent");
    let spec = crate::acp::launch::AgentSpec {
        name: "fake".to_string(),
        program: python,
        args: vec![script.to_string_lossy().into_owned()],
        env: BTreeMap::new(),
        cwd: Some(directory.path().to_path_buf()),
    };
    let prepared = PreparedLaunch::inspect(spec, &std::env::current_dir().unwrap())
        .expect("the declaration passes the policy");
    let digest = prepared.digest().to_string();
    let program = prepared.program().to_string_lossy().into_owned();
    let args = vec![
        "--program".to_string(),
        program,
        "--arg".to_string(),
        script.to_string_lossy().into_owned(),
        "--cwd".to_string(),
        directory.path().to_string_lossy().into_owned(),
        "--name".to_string(),
        "fake".to_string(),
        "--digest".to_string(),
        digest.clone(),
    ];
    assert_eq!(connect_main(&args), 0, "the approved launch connects");

    // The same flags with a digest for something else are refused: an approval
    // is for one command, not for a command family.
    let mut stale = args.clone();
    let last = stale.len() - 1;
    stale[last] = "0".repeat(64);
    assert_eq!(connect_main(&stale), 1, "a stale digest does not launch");
}

// ------------------------------------------------------------------
// Turns. The scripted cases drive the same wait the connection uses, so a
// turn's rules are tested without a process; the last case runs the real
// fake Agent over real pipes.
// ------------------------------------------------------------------

/// An answer to request `id` carrying `result`.
fn answered(id: i64, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

/// One `session/update` notification for `session`.
fn update(session: &str, update: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": { "sessionId": session, "update": update },
    })
}

/// One request the Agent makes while a turn is outstanding.
fn request(id: Value, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

/// Wait for the answer to request 2 the way `Connection` does, against a
/// scripted Agent, and report what was written and what was recorded.
fn turn(
    session: Option<&str>,
    frames: Vec<Value>,
) -> (Vec<u8>, TurnReport, Result<Value, ConnectError>) {
    let mut written = Vec::new();
    let mut peer = Peer::new(&mut written);
    let mut report = TurnReport::default();
    let outcome = await_response(
        &mut peer,
        &scripted(frames),
        &mut BTreeSet::new(),
        &Id::Number(2),
        session,
        &mut report,
        Instant::now() + Duration::from_millis(250),
    );
    (written, report, outcome)
}

#[test]
fn a_turn_keeps_the_text_it_streamed_and_counts_its_tool_calls_once() {
    let (_, report, outcome) = turn(
        Some("s-1"),
        vec![
            update(
                "s-1",
                json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "Hel" } }),
            ),
            update(
                "s-1",
                json!({ "sessionUpdate": "tool_call", "toolCallId": "call-1" }),
            ),
            update(
                "s-1",
                json!({ "sessionUpdate": "tool_call_update", "toolCallId": "call-1" }),
            ),
            update(
                "s-1",
                json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "lo" } }),
            ),
            answered(2, json!({ "stopReason": "end_turn" })),
        ],
    );
    outcome.expect("the answer ends the turn");
    assert_eq!(report.text, "Hello", "the chunks are joined in order");
    assert_eq!(
        report.tool_calls.len(),
        1,
        "an update for a call already counted is the same call"
    );
}

#[test]
fn an_update_for_another_session_is_not_attributed_to_this_turn() {
    let (_, report, outcome) = turn(
        Some("s-1"),
        vec![
            update(
                "s-2",
                json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "not mine" } }),
            ),
            answered(2, json!({ "stopReason": "end_turn" })),
        ],
    );
    outcome.expect("the answer still ends the turn");
    assert!(
        report.text.is_empty(),
        "another session's words are not this turn's answer"
    );
}

#[test]
fn a_permission_request_is_denied_and_answered() {
    let (written, report, outcome) = turn(
        Some("s-1"),
        vec![
            request(
                json!("perm-1"),
                "session/request_permission",
                json!({
                    "sessionId": "s-1",
                    "toolCall": { "toolCallId": "call-1", "title": "Write a file" },
                    "options": [],
                }),
            ),
            answered(2, json!({ "stopReason": "end_turn" })),
        ],
    );
    outcome.expect("a denied request does not end the turn");
    assert_eq!(report.denied, vec!["Write a file".to_string()]);

    // The answer the Agent receives: `cancelled`, the protocol's own word for
    // an undecided request, so its turn continues instead of hanging.
    let frame: Value = serde_json::from_slice(&written).expect("one answer frame");
    assert_eq!(frame["id"], json!("perm-1"));
    assert_eq!(frame["result"]["outcome"]["outcome"], json!("cancelled"));
}

#[test]
fn a_request_this_client_does_not_implement_is_answered_with_an_error() {
    let (written, report, outcome) = turn(
        Some("s-1"),
        vec![
            request(
                json!("fs-1"),
                "fs/read_text_file",
                json!({ "path": "/etc/passwd" }),
            ),
            answered(2, json!({ "stopReason": "end_turn" })),
        ],
    );
    outcome.expect("a refused callback does not end the turn");
    assert_eq!(report.refused, vec!["fs/read_text_file".to_string()]);

    let frame: Value = serde_json::from_slice(&written).expect("one answer frame");
    assert_eq!(frame["id"], json!("fs-1"));
    assert_eq!(
        frame["error"]["code"],
        json!(-32601),
        "method not found: this client advertises no filesystem capability"
    );
}

#[test]
fn a_turn_that_is_never_answered_times_out() {
    let (_sender, inbox) = silent();
    let mut written = Vec::new();
    let mut peer = Peer::new(&mut written);
    let mut report = TurnReport::default();
    let outcome = await_response(
        &mut peer,
        &inbox,
        &mut BTreeSet::new(),
        &Id::Number(2),
        Some("s-1"),
        &mut report,
        Instant::now() + Duration::from_millis(50),
    );
    match outcome {
        Err(ConnectError::Timeout) => {}
        other => panic!("a silent turn is a timeout, got {other:?}"),
    }
}

#[test]
fn the_late_answer_to_an_abandoned_turn_does_not_poison_the_next_one() {
    // The shape a timeout leaves behind: the turn it gave up on is answered
    // after it stopped waiting, and that answer reaches the next wait first.
    let mut written = Vec::new();
    let mut peer = Peer::new(&mut written);
    let mut report = TurnReport::default();
    let mut abandoned = BTreeSet::new();
    abandoned.insert(Id::Number(2).key());
    let outcome = await_response(
        &mut peer,
        &scripted(vec![
            answered(2, json!({ "stopReason": "cancelled" })),
            answered(3, json!({ "stopReason": "end_turn" })),
        ]),
        &mut abandoned,
        &Id::Number(3),
        Some("s-1"),
        &mut report,
        Instant::now() + Duration::from_millis(250),
    );
    assert_eq!(
        outcome.expect("the live answer still ends the turn")["stopReason"],
        "end_turn"
    );
    assert!(
        abandoned.is_empty(),
        "the abandoned id is spent once its answer is dropped"
    );
}

#[test]
fn a_session_is_asked_for_in_the_approved_directory_and_no_mcp_servers() {
    let params = session_new_params(Path::new("/work/project"));
    assert_eq!(params["cwd"], json!("/work/project"));
    assert_eq!(
        params["mcpServers"],
        json!([]),
        "an ACP-supplied MCP server would be an unapproved executable"
    );
}

#[test]
fn a_prompt_carries_one_text_block() {
    let params = prompt_params("s-1", "do the thing");
    assert_eq!(params["sessionId"], json!("s-1"));
    assert_eq!(
        params["prompt"],
        json!([{ "type": "text", "text": "do the thing" }])
    );
}

#[test]
fn a_cancel_is_a_notification_and_takes_no_answer() {
    let Some(python) = python3() else {
        return;
    };
    let directory = tempfile::tempdir().expect("a scratch directory");
    let script = directory.path().join("fake_agent.py");
    std::fs::write(&script, FAKE_AGENT).expect("write the fake agent");
    let prepared = approved(crate::acp::launch::AgentSpec {
        name: "fake".to_string(),
        program: python,
        args: vec![script.to_string_lossy().into_owned()],
        env: BTreeMap::new(),
        cwd: Some(directory.path().to_path_buf()),
    });
    let mut connection = Connection::start(prepared).expect("the fake agent negotiates");
    let session = connection
        .open_session(directory.path())
        .expect("the fake agent opens a session");
    // The fake agent says nothing about a cancel, so this returning at all is
    // the property under test: a cancel is written and not waited on.
    connection
        .cancel(&session)
        .expect("a cancel is a notification, not a request");
    connection.close();
}

#[test]
fn a_real_turn_streams_text_and_a_denied_permission() {
    let Some(python) = python3() else {
        return;
    };
    let directory = tempfile::tempdir().expect("a scratch directory");
    let script = directory.path().join("fake_agent.py");
    std::fs::write(&script, FAKE_AGENT).expect("write the fake agent");
    let prepared = approved(crate::acp::launch::AgentSpec {
        name: "fake".to_string(),
        program: python,
        args: vec![script.to_string_lossy().into_owned()],
        env: BTreeMap::new(),
        cwd: Some(directory.path().to_path_buf()),
    });
    let mut connection = Connection::start(prepared).expect("the fake agent negotiates");
    let session = connection
        .open_session(directory.path())
        .expect("the fake agent opens a session");
    assert_eq!(session, "s-1");
    let report = connection.prompt(&session, "hello").expect("one turn runs");
    connection.close();

    assert_eq!(report.stop_reason, "end_turn");
    assert_eq!(
        report.text, "permission cancelled",
        "the Agent's answer, and its own report of what the denial said"
    );
    assert_eq!(report.denied, vec!["Write a file".to_string()]);
    assert_eq!(report.tool_calls.len(), 1);
}
