//! A peer's capabilities as one local provider.

use std::sync::Arc;

use async_trait::async_trait;
use capability::{
    CapabilityCall, CapabilityDescriptor, CapabilityError, CapabilityOutput, CapabilityProvider,
    ProviderHealth, ProviderId, ProviderKind, remote_provider_id,
};

use crate::service::FederationNode;

/// One peer, exposed as the provider a workspace dispatches remote bindings to.
pub struct RemoteCapabilityProvider {
    node: capability::NodeId,
    provider: ProviderId,
    federation: Arc<FederationNode>,
    descriptors: Vec<CapabilityDescriptor>,
}

impl RemoteCapabilityProvider {
    /// Build the provider for one peer from the descriptors that peer offered.
    pub fn new(
        node: capability::NodeId,
        federation: Arc<FederationNode>,
        descriptors: Vec<CapabilityDescriptor>,
    ) -> Self {
        Self {
            provider: remote_provider_id(&node),
            node,
            federation,
            descriptors,
        }
    }

    /// The peer this provider speaks to.
    pub fn node(&self) -> &capability::NodeId {
        &self.node
    }
}

#[async_trait]
impl CapabilityProvider for RemoteCapabilityProvider {
    fn id(&self) -> &ProviderId {
        &self.provider
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Remote {
            node: self.node.clone(),
        }
    }

    async fn describe(&self) -> Result<Vec<CapabilityDescriptor>, CapabilityError> {
        Ok(self.descriptors.clone())
    }

    async fn invoke(&self, call: CapabilityCall<'_>) -> Result<CapabilityOutput, CapabilityError> {
        let scope = crate::InvocationScope {
            operation: Some(call.capability.name().to_string()),
            resource: call
                .input
                .get("path")
                .or_else(|| call.input.get("uri"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            workspace: Some(call.context.workspace.to_string()),
        };
        self.federation
            .invoke_scoped(
                &self.node,
                call.capability,
                call.input.clone(),
                Some(&scope),
                call.context,
            )
            .await
    }

    async fn health(&self) -> ProviderHealth {
        ProviderHealth::Available
    }
}
