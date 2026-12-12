//! The Agent Client Protocol (ACP) adapter.

pub(crate) mod client;
pub(crate) mod hosts;
pub(crate) mod jsonrpc;
pub(crate) mod launch;
pub(crate) mod protocol;
pub(crate) mod server;
pub(crate) mod transport;
pub(crate) mod updates;

pub(crate) use server::serve;
