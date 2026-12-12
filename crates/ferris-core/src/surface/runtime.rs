//! What a surface provider is, independent of where it runs.

use serde_json::Value;

use super::contract::SurfaceContract;
use super::document::SurfaceDocument;
use super::{Generation, InstanceId, Revision, SurfaceError};

/// One request for a frame.
#[derive(Debug, Clone, PartialEq)]
pub struct SurfaceRequest {
    /// The instance the host is rendering.
    pub instance: InstanceId,
    /// The generation the request is for.
    pub generation: Generation,
    /// The revision the host is moving from.
    pub revision: Revision,
    /// The mount props the parent supplied.
    pub props: Value,
}

/// A provider of one surface.
pub trait SurfaceProvider: Send + Sync + 'static {
    /// The contract this provider answers.
    fn contract(&self) -> &SurfaceContract;

    /// Produce the document for a request.
    fn frame(&self, request: &SurfaceRequest) -> Result<SurfaceDocument, SurfaceError>;
}
