//! End-to-end local IPC tests: a real Host, a real endpoint, a real client.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::runtime::client::{ClientError, RuntimeClient};
use crate::runtime::config::RuntimeConfig;
use crate::runtime::contract::{
    CommandOutcome, Cursor, EventPayload, ExecutionStatus, HostPhase, PrincipalKind, Response,
    ServerFrame, ShutdownMode,
};
use crate::runtime::host::RuntimeHost;
use crate::runtime::ids::ExecutionId;

#[cfg(unix)]
#[test]
fn a_terminal_client_creates_a_session_and_reads_a_turn_over_local_ipc() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut config = RuntimeConfig::with_data_dir(dir.path().join("runtime"));
    config.workspace_root = workspace;
    config.echo = true;
    config.shutdown_grace = Duration::ZERO;
    let data_dir = config.data_dir.clone();

    let server_config = config.clone();
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("server runtime");
        runtime.block_on(async move {
            let host = RuntimeHost::open(server_config)
                .await
                .expect("the Host opens");
            let serving =
                tokio::spawn(crate::runtime::server::IpcServer::new(host.clone()).serve());
            ready_tx.send(()).expect("test thread is listening");
            let stopped = tokio::time::timeout(Duration::from_secs(20), async {
                while host.phase() == HostPhase::Ready {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(stopped.is_ok(), "the client never stopped the Host");
            host.drain().await;
            serving
                .await
                .expect("transport task")
                .expect("transport served cleanly");
        });
    });

    ready_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the Host thread started");

    // The transport serves before the discovery record is written, so retry
    // rather than assuming the first connect after `ready` succeeds.
    let deadline = Instant::now() + Duration::from_secs(10);
    let (client, frames) = loop {
        match RuntimeClient::connect(&data_dir, crate::runtime::client::tui_info()) {
            Ok(pair) => break pair,
            Err(error) => {
                assert!(Instant::now() < deadline, "cannot connect: {error}");
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    };
    assert_eq!(client.principal().kind, PrincipalKind::LocalUser);
    assert!(matches!(client.ping().expect("liveness"), Response::Pong));

    // Subscribe from the current head: every boundary of the next turn must
    // reach the client as a committed event.
    let head = client.status().expect("status").journal_head;
    match client
        .subscribe(Some(Cursor { sequence: head }))
        .expect("subscribe")
    {
        Response::Subscribed(subscribed) => {
            // next_cursor is the last sequence the replay covers, so live
            // events start at head + 1 rather than the cursor being head + 1.
            assert_eq!(subscribed.next_cursor.sequence, head);
        }
        other => panic!("subscribe answered with {other:?}"),
    }

    let session = client.create_session("local ipc").expect("create session");
    let sessions = client.sessions().expect("list sessions");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_id, session);

    match client.trash_session(session).expect("park the session") {
        CommandOutcome::Accepted { .. } => {}
        other => panic!("parking rejected: {other:?}"),
    }
    assert!(
        client.sessions().expect("list sessions").is_empty(),
        "a parked chat is out of the list"
    );
    let bin = client.trash().expect("the bin");
    assert_eq!(bin.len(), 1, "the bin lists the parked chat");
    assert_eq!(bin[0].session_id, session);
    match client
        .restore_session(session)
        .expect("restore the session")
    {
        CommandOutcome::Accepted { .. } => {}
        other => panic!("restore rejected: {other:?}"),
    }
    assert_eq!(
        client.sessions().expect("list sessions").len(),
        1,
        "restore puts the chat back"
    );
    assert!(client.trash().expect("the bin").is_empty());

    let listed = client.review(session, None).expect("review query");
    assert_eq!(listed.state, "unsupported");
    assert!(listed.changes.is_empty());
    let named = client
        .review(session, Some("src/lib.rs"))
        .expect("named review query");
    assert!(named.diff.is_none());

    let outcome = client
        .send_message(session, "hello over the socket", Vec::new())
        .expect("send turn");
    let execution: ExecutionId = match outcome {
        CommandOutcome::Accepted { operation_id, .. } => {
            operation_id.as_str().parse().expect("execution id")
        }
        other => panic!("turn rejected: {other:?}"),
    };

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let projection = client.session(session).expect("session query");
        let projection = projection.expect("session exists");
        if projection
            .executions
            .iter()
            .any(|view| view.execution_id == execution && view.status == ExecutionStatus::Completed)
        {
            assert_eq!(projection.messages.len(), 2);
            assert!(
                projection.messages[1]
                    .text
                    .contains("hello over the socket")
            );
            break;
        }
        assert!(Instant::now() < deadline, "the turn never completed");
        std::thread::sleep(Duration::from_millis(10));
    }

    let mut seen: Vec<&'static str> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !seen.contains(&"turn_succeeded") {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match frames.recv_timeout(remaining) {
            Ok(ServerFrame::Event { event, .. }) => match &event.payload {
                EventPayload::TurnRequested { .. } => seen.push("turn_requested"),
                EventPayload::TurnSucceeded { .. } => seen.push("turn_succeeded"),
                _ => {}
            },
            Ok(_) => {}
            Err(error) => panic!("no committed turn event arrived: {error}"),
        }
    }
    assert!(seen.contains(&"turn_requested"));

    // A second client is a second view of the same Host, not a second Host.
    let (other, _other_frames) =
        RuntimeClient::connect(&data_dir, crate::runtime::client::tui_info())
            .expect("second client");
    assert_eq!(other.workspace_id(), client.workspace_id());
    assert_eq!(other.principal().id, client.principal().id);
    assert_eq!(other.sessions().expect("list").len(), 1);

    match client.shutdown(ShutdownMode::Graceful).expect("shutdown") {
        CommandOutcome::Accepted { .. } => {}
        other => panic!("shutdown rejected: {other:?}"),
    }
    server.join().expect("server thread");
    assert!(
        !data_dir.join("runtime.json").exists(),
        "the discovery record outlived the Host"
    );
    // Each connection file is half a megabyte, so one left behind is not a
    // stale inode but a leak that grows with every run.
    assert!(
        std::fs::read_dir(data_dir.join("ipc"))
            .expect("the connection directory")
            .next()
            .is_none(),
        "the connection directory kept a queue after the Host stopped"
    );

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match client.ping() {
            Err(ClientError::Closed) => break,
            Err(other) => panic!("unexpected disconnect error: {other}"),
            Ok(response) => {
                assert!(
                    Instant::now() < deadline,
                    "client still connected: {response:?}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

/// A default Runtime Host carries a picture at the documented image limits over
/// one IPC frame, and advertises those limits in its handshake.
#[cfg(unix)]
#[test]
fn a_default_host_carries_an_image_at_the_documented_limit() {
    use crate::runtime::contract::{
        DEFAULT_MAX_FRAME_BYTES, ImageAttachment, ImageRef, MAX_IMAGE_BYTES,
        MAX_MESSAGE_IMAGE_BYTES, MAX_MESSAGE_IMAGES, MessageRole, RejectionCode,
    };

    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut config = RuntimeConfig::with_data_dir(dir.path().join("runtime"));
    config.workspace_root = workspace;
    config.echo = true;
    config.shutdown_grace = Duration::ZERO;
    assert_eq!(config.max_frame_bytes, DEFAULT_MAX_FRAME_BYTES);
    let data_dir = config.data_dir.clone();

    let server_config = config.clone();
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("server runtime");
        runtime.block_on(async move {
            let host = RuntimeHost::open(server_config)
                .await
                .expect("the Host opens");
            let serving =
                tokio::spawn(crate::runtime::server::IpcServer::new(host.clone()).serve());
            ready_tx.send(()).expect("test thread is listening");
            let stopped = tokio::time::timeout(Duration::from_secs(60), async {
                while host.phase() == HostPhase::Ready {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(stopped.is_ok(), "the client never stopped the Host");
            host.drain().await;
            serving
                .await
                .expect("transport task")
                .expect("transport served cleanly");
        });
    });
    ready_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the Host thread started");

    let deadline = Instant::now() + Duration::from_secs(20);
    let (client, _frames) = loop {
        match RuntimeClient::connect(&data_dir, crate::runtime::client::tui_info()) {
            Ok(pair) => break pair,
            Err(error) => {
                assert!(Instant::now() < deadline, "cannot connect: {error}");
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    };
    assert_eq!(
        client.max_frame_bytes(),
        DEFAULT_MAX_FRAME_BYTES,
        "the handshake names the default frame bound"
    );
    assert!(client.max_frame_bytes() > 1024 * 1024);
    assert!(
        client.max_message_image_bytes() == MAX_MESSAGE_IMAGE_BYTES
            && client.max_image_bytes() == MAX_IMAGE_BYTES
            && client.max_message_images() == MAX_MESSAGE_IMAGES,
        "the handshake names the image ceilings the Host enforces"
    );

    let decoded = MAX_IMAGE_BYTES;
    let len = decoded.div_ceil(3) * 4;
    let pad = match decoded % 3 {
        0 => 0,
        1 => 2,
        _ => 1,
    };
    let mut base64 = "A".repeat(len - pad);
    base64.push_str(&"=".repeat(pad));
    let image = ImageAttachment {
        name: "limit.png".to_string(),
        mime: "image/png".to_string(),
        base64: base64.clone(),
    };
    let session = client
        .create_session("image limit")
        .expect("create session");
    let outcome = client
        .send_message(session, "look at this", vec![image])
        .expect("an image at the documented limit reaches the Host");
    let execution: ExecutionId = match outcome {
        CommandOutcome::Accepted { operation_id, .. } => {
            operation_id.as_str().parse().expect("execution id")
        }
        other => panic!("an image at the limit was refused: {other:?}"),
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let projection = client.session(session).expect("session query");
        let projection = projection.expect("session exists");
        if projection
            .executions
            .iter()
            .any(|view| view.execution_id == execution && view.status == ExecutionStatus::Completed)
        {
            let prompt = projection
                .messages
                .iter()
                .find(|message| message.role == MessageRole::User)
                .expect("the prompt row");
            assert_eq!(
                prompt.images,
                vec![ImageRef {
                    name: "limit.png".to_string(),
                    mime: "image/png".to_string(),
                    bytes: decoded as u64,
                }]
            );
            break;
        }
        assert!(Instant::now() < deadline, "the turn never completed");
        std::thread::sleep(Duration::from_millis(10));
    }

    // Past the picture ceiling is a typed rejection, and the connection stays up.
    let mut over = base64;
    over.push_str("AAAA");
    let oversized = ImageAttachment {
        name: "over.png".to_string(),
        mime: "image/png".to_string(),
        base64: over,
    };
    let error = client
        .send_message(session, "too big", vec![oversized])
        .expect_err("past the image ceiling is refused");
    assert!(
        matches!(error, ClientError::Rejected(ref rejection) if rejection.code == RejectionCode::InvalidRequest),
        "{error:?}"
    );
    assert!(matches!(
        client.ping().expect("still connected"),
        Response::Pong
    ));

    // A text-only request past the frame bound is refused before writing, in
    // the protocol's own frame_too_large class, and the connection stays up.
    let huge = "x".repeat(DEFAULT_MAX_FRAME_BYTES);
    let error = client
        .send_message(session, huge, Vec::new())
        .expect_err("past the frame bound is refused");
    assert!(
        matches!(
            error,
            ClientError::Protocol(ref protocol)
                if protocol.code == crate::runtime::contract::ProtocolErrorCode::FrameTooLarge
        ),
        "{error:?}"
    );
    assert!(matches!(
        client.ping().expect("still connected"),
        Response::Pong
    ));

    match client.shutdown(ShutdownMode::Graceful).expect("shutdown") {
        CommandOutcome::Accepted { .. } => {}
        other => panic!("shutdown rejected: {other:?}"),
    }
    server.join().expect("server thread");
}

#[cfg(unix)]
#[test]
fn a_client_without_a_host_reports_that_the_host_is_not_running() {
    let dir = tempfile::tempdir().unwrap();
    match RuntimeClient::connect(dir.path(), crate::runtime::client::tui_info()) {
        Err(ClientError::Discovery(error)) => {
            assert!(error.to_string().contains("start `bsh host` first"));
        }
        Ok(_) => panic!("a client connected without a Host"),
        Err(other) => panic!("expected discovery failure, got {other}"),
    }
}

#[cfg(unix)]
#[test]
fn the_connection_directory_is_cleared_of_what_a_killed_host_left() {
    use super::ConnectionDirectory;

    let dir = tempfile::tempdir().unwrap();
    let ipc = dir.path().join("ipc");
    std::fs::create_dir_all(&ipc).unwrap();
    let queue = crate::runtime::queue::Queue::create_in(&ipc).expect("a connection file");
    let queued = queue.path().to_path_buf();
    let scratch = ipc.join("client-1-0.tmp");
    std::fs::write(&scratch, b"a half-written header").unwrap();

    let directory =
        ConnectionDirectory::create_with(&ipc, super::restrict).expect("the directory opens");
    assert!(!queued.exists(), "a queue a killed Host left is removed");
    assert!(!scratch.exists(), "a killed create's scratch is removed");
    directory.sweep();
    assert!(
        std::fs::read_dir(&ipc)
            .expect("the directory is readable")
            .next()
            .is_none(),
        "nothing of the transport is left behind"
    );
}

/// A connection directory whose owner-only policy cannot be applied stops the
/// Host: no discovery record is published and a directory this serve created
/// is removed again (#528).
#[cfg(unix)]
#[test]
fn a_directory_that_cannot_be_made_owner_only_stops_the_host_serving() {
    use super::{IpcServer, ServerError};

    fn deny(path: &std::path::Path) -> Result<(), ServerError> {
        Err(ServerError::Permissions {
            path: path.display().to_string(),
            operation: "owner-only permission setup",
            source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        })
    }

    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut config = RuntimeConfig::with_data_dir(dir.path().join("runtime"));
    config.workspace_root = workspace;
    config.echo = true;
    config.shutdown_grace = Duration::ZERO;
    let ipc_dir = config.ipc_dir.clone();
    let endpoint = config.endpoint_path();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("server runtime");
    runtime.block_on(async move {
        let host = RuntimeHost::open(config).await.expect("the Host opens");
        let mut server = IpcServer::new(host);
        server.restrict = Some(deny);
        let error = server
            .serve()
            .await
            .expect_err("a directory that cannot be restricted is not served");
        assert!(matches!(error, ServerError::Permissions { .. }), "{error}");
        let message = error.to_string();
        assert!(
            message.contains(&ipc_dir.display().to_string()),
            "the error names the directory: {message}"
        );
        assert!(
            message.contains("owner-only permission setup"),
            "the error names the operation: {message}"
        );
        assert!(
            !endpoint.exists(),
            "no discovery record is published when the directory is not hardened"
        );
        assert!(
            !ipc_dir.exists(),
            "the directory this serve created is removed again"
        );
    });
}

/// A directory that existed before the Host served is hardened in place and
/// left in place when hardening fails.
#[cfg(unix)]
#[test]
fn a_directory_that_cannot_be_made_owner_only_is_not_removed() {
    use super::{ConnectionDirectory, ServerError};

    fn deny(path: &std::path::Path) -> Result<(), ServerError> {
        Err(ServerError::Permissions {
            path: path.display().to_string(),
            operation: "owner-only permission setup",
            source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        })
    }

    let dir = tempfile::tempdir().unwrap();
    let ipc = dir.path().join("ipc");
    std::fs::create_dir_all(&ipc).unwrap();
    let error = match ConnectionDirectory::create_with(&ipc, deny) {
        Ok(_) => panic!("a directory that cannot be restricted is not served"),
        Err(error) => error,
    };
    assert!(matches!(error, ServerError::Permissions { .. }), "{error}");
    assert!(ipc.exists(), "a directory the Host did not create stays");
}

/// The connection directory the Host serves from is owner-only on Unix.
#[cfg(unix)]
#[test]
fn the_connection_directory_is_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    use super::ConnectionDirectory;

    let dir = tempfile::tempdir().unwrap();
    let ipc = dir.path().join("ipc");
    let directory =
        ConnectionDirectory::create_with(&ipc, super::restrict).expect("the directory opens");
    let mode = std::fs::metadata(&ipc).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700, "the connection directory is owner-only");
    directory.sweep();
}

/// Finished connection tasks are joined while the Host keeps serving, so a
/// Host long-lived across many client disconnects does not retain one handle
/// per connection it ever accepted.
#[cfg(unix)]
#[test]
fn finished_connections_are_reaped_while_the_host_serves() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::IpcServer;

    const CONNECTIONS: usize = 12;

    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut config = RuntimeConfig::with_data_dir(dir.path().join("runtime"));
    config.workspace_root = workspace;
    config.echo = true;
    config.shutdown_grace = Duration::ZERO;
    // A small ceiling makes a permit block the accept path while connections
    // are active, the case where reaping must still happen.
    config.max_connections = 2;
    let data_dir = config.data_dir.clone();

    let reaped = Arc::new(AtomicUsize::new(0));
    let server_reaped = Arc::clone(&reaped);
    let server_config = config.clone();
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("server runtime");
        runtime.block_on(async move {
            let host = RuntimeHost::open(server_config)
                .await
                .expect("the Host opens");
            let mut server = IpcServer::new(host.clone());
            server.reaped = server_reaped;
            let serving = tokio::spawn(server.serve());
            ready_tx.send(()).expect("test thread is listening");
            let stopped = tokio::time::timeout(Duration::from_secs(30), async {
                while host.phase() == HostPhase::Ready {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(stopped.is_ok(), "the client never stopped the Host");
            host.drain().await;
            serving
                .await
                .expect("transport task")
                .expect("transport served cleanly");
        });
    });
    ready_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the Host thread started");

    let mut deadline = Instant::now() + Duration::from_secs(10);
    for _ in 0..CONNECTIONS {
        let (client, frames) = loop {
            match RuntimeClient::connect(&data_dir, crate::runtime::client::tui_info()) {
                Ok(pair) => break pair,
                Err(error) => {
                    assert!(Instant::now() < deadline, "cannot connect: {error}");
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        };
        assert!(matches!(client.ping().expect("liveness"), Response::Pong));
        drop(frames);
        drop(client);
        deadline = Instant::now() + Duration::from_secs(10);
    }

    let deadline = Instant::now() + Duration::from_secs(30);
    while reaped.load(Ordering::SeqCst) < CONNECTIONS {
        assert!(
            Instant::now() < deadline,
            "only {} of {CONNECTIONS} finished connection tasks were reaped while serving",
            reaped.load(Ordering::SeqCst)
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // The Host still serves after all those disconnects and stops cleanly.
    let deadline = Instant::now() + Duration::from_secs(10);
    let (client, _frames) = loop {
        match RuntimeClient::connect(&data_dir, crate::runtime::client::tui_info()) {
            Ok(pair) => break pair,
            Err(error) => {
                assert!(Instant::now() < deadline, "cannot connect: {error}");
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    };
    assert!(matches!(client.ping().expect("liveness"), Response::Pong));
    match client.shutdown(ShutdownMode::Graceful).expect("shutdown") {
        CommandOutcome::Accepted { .. } => {}
        other => panic!("shutdown rejected: {other:?}"),
    }
    server.join().expect("server thread");
}

/// A cold session request is handled on a blocking worker: while one
/// connection waits on a session's disk read, another connection's request is
/// still answered, even on a Host whose runtime has a single worker (#530).
#[cfg(unix)]
#[test]
fn a_slow_cold_session_request_does_not_stall_the_other_connections() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let root = std::fs::canonicalize(&workspace).unwrap();
    let mut config = RuntimeConfig::with_data_dir(dir.path().join("runtime"));
    config.workspace_root = workspace;
    config.echo = true;
    config.shutdown_grace = Duration::ZERO;
    let data_dir = config.data_dir.clone();

    let server_config = config.clone();
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        // One worker, so a request handled on it would stall every other
        // connection rather than merely occupying one of several.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("server runtime");
        runtime.block_on(async move {
            let host = RuntimeHost::open(server_config)
                .await
                .expect("the Host opens");
            let serving =
                tokio::spawn(crate::runtime::server::IpcServer::new(host.clone()).serve());
            ready_tx.send(()).expect("test thread is listening");
            let stopped = tokio::time::timeout(Duration::from_secs(20), async {
                while host.phase() == HostPhase::Ready {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(stopped.is_ok(), "the client never stopped the Host");
            host.drain().await;
            serving
                .await
                .expect("transport task")
                .expect("transport served cleanly");
        });
    });
    ready_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the Host thread started");

    let deadline = Instant::now() + Duration::from_secs(10);
    let connect = |data_dir: &std::path::Path| loop {
        match RuntimeClient::connect(data_dir, crate::runtime::client::tui_info()) {
            Ok(pair) => break pair,
            Err(error) => {
                assert!(Instant::now() < deadline, "cannot connect: {error}");
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    };
    let (client, _frames) = connect(&data_dir);
    let (other, _other_frames) = connect(&data_dir);

    // A chat another interface wrote: listed from the store's index, with its
    // document still on disk.
    let workspace_key = client.workspace_id().to_string();
    let cold: crate::runtime::ids::SessionId = {
        let store = crate::store::Store::open_over(
            &[(workspace_key.clone(), root.display().to_string())],
            dir.path().join("quarantine"),
        );
        let mut session = crate::model::Session::new(&workspace_key, "cold chat");
        session
            .messages
            .push(crate::model::ChatMessage::user("a row from cold chat"));
        store
            .save(&session)
            .expect("the other writer saves the chat");
        session.id.parse().expect("a session id")
    };
    let listed = client.sessions().expect("list sessions");
    assert!(
        listed.iter().any(|row| row.session_id == cold),
        "the other writer's chat is listed"
    );

    let held = crate::store::cold_gate::hold(&cold.to_string());
    let reader = {
        let client = client.clone();
        std::thread::spawn(move || client.session(cold))
    };
    held.wait_entered();

    // The read is held inside its disk work; the other connection is served.
    let ping = other.request_within(
        crate::runtime::contract::Request::Ping,
        Duration::from_secs(10),
    );
    assert!(
        matches!(ping, Ok(Response::Pong)),
        "another connection is answered while a cold read is held: {ping:?}"
    );
    assert!(
        other.sessions().expect("list sessions").len() == 1,
        "the other connection lists the Host's chats"
    );

    held.release();
    let session = reader
        .join()
        .expect("the reader finished")
        .expect("the session query was answered")
        .expect("the chat exists");
    assert_eq!(session.title, "cold chat");
    assert!(
        session
            .messages
            .iter()
            .any(|message| message.text == "a row from cold chat"),
        "the cold transcript reached the client"
    );
    drop(held);

    match client.shutdown(ShutdownMode::Graceful).expect("shutdown") {
        CommandOutcome::Accepted { .. } => {}
        other => panic!("shutdown rejected: {other:?}"),
    }
    server.join().expect("server thread");
}
