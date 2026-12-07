//! The Agent Client Protocol (ACP) adapter.
//!
//! ACP is the editor-facing protocol: an IDE - Zed, Neovim and anything else
//! that speaks it - starts an agent as a child process and drives it over
//! stdin/stdout with JSON-RPC frames. This module makes BSH such an agent, and
//! it is an *adapter*, not a second runtime: every method it answers is a
//! command to the BSH Runtime Host (RFC-011) and every update it sends is a
//! fact the Host already journalled or streamed. The window and the terminal
//! keep using the same Host, so an IDE turn and a desktop turn are one session
//! with one approval record.
//!
//! The pieces, from the outside in:
//!
//! - [`protocol::v1`] - the ACP wire types of the negotiated version. Nothing
//!   in this module invents a field the protocol does not define.
//! - [`jsonrpc`] - the JSON-RPC 2.0 envelope: message classification, error
//!   codes and a bounded frame reader, plus [`jsonrpc::FrameReader`].
//! - [`transport`] - stdio: one writer for the connection, a reader thread and
//!   the merged [`transport::Inbox`] the server loop drains.
//! - [`server`] - the state machine: methods to commands, events to
//!   `session/update`, approvals to `session/request_permission`.
//! - [`hosts`] - the Host of *another* folder: a session belongs to the folder
//!   that created it, so an editor that switched projects loads it from that
//!   folder's Host, not from the one this process serves.
//! - [`updates`] - the pure projection from Host facts to ACP updates.
//! - [`launch`] - the policy in front of an external Agent's process: an
//!   absolute executable, argv as argv, an owned environment, and one approval
//!   digest per exact command.
//! - [`client`] - the other role: BSH driving an external Agent over the pipes
//!   [`launch`] approved, negotiating the version before anything else, then
//!   creating sessions and following their turns.
//! - [`cli`] follows the same shape as the other subcommands but lives in
//!   [`crate::runtime::cli`], where the Host configuration is built; the
//!   `bsh acp connect` half lives beside [`client`] because it parses the
//!   Agent's launch, not the Host's.
//!
//! Two rules hold everywhere below: **stdout carries frames only** (diagnostics
//! go to the log file), and **one turn is one outstanding `session/prompt`**
//! (a second prompt for a busy session is refused rather than queued, because
//! the Host runs one turn per session).

pub(crate) mod client;
pub(crate) mod hosts;
pub(crate) mod jsonrpc;
pub(crate) mod launch;
pub(crate) mod protocol;
pub(crate) mod server;
pub(crate) mod transport;
pub(crate) mod updates;

pub(crate) use server::serve;
