//! Optional provider adapters shipped as plugins over the extensible
//! [`crate::decision::config::DecisionProviderAdapter`] seam.
//!
//! The core runtime registers the generic JSON-over-HTTP adapter (`http`) and
//! keeps deterministic/mock built in; Jev is an optional plugin adapter and
//! never required. Hosts register the adapters they ship.

pub mod http_json;
pub mod jev;
pub mod llm;
pub mod systemone;

pub use http_json::{
    HttpJsonAdapter, HttpJsonProviderAdapter, JsonHttpTransport, MockJsonHttpTransport,
    ReqwestJsonTransport,
};
pub use jev::{HttpJevTransport, JevAdapter, JevProviderAdapter, JevTransport, MockJevTransport};
pub use systemone::{SystemOneAdapter, SystemOneOptions, SystemOneProviderAdapter};

pub use llm::{LlmDecisionProvider, LlmDecisionProviderAdapter};
