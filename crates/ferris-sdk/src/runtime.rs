//! Author-facing extension trait and runtime adapter.

use std::path::PathBuf;

use ferris_core::Runtime;

use crate::{Contribution, ContributionRef, InvokeContext, RuntimeContext};
use serde_json::Value;

use crate::error::{Result, runtime as runtime_error};
use crate::manifest::ExtensionManifest;

/// One invocation addressed to an extension.
#[derive(Debug, Clone)]
pub struct Call {
    /// Contribution being invoked.
    pub contribution: ContributionRef,
    /// Opaque input.
    pub input: Value,
}

impl Call {
    /// The contribution id.
    pub fn id(&self) -> &str {
        &self.contribution.id
    }

    /// The contribution kind.
    pub fn kind(&self) -> &str {
        &self.contribution.kind
    }
}

/// Context available while an extension starts.
#[derive(Debug, Clone)]
pub struct ExtensionContext {
    /// Framework runtime context.
    pub runtime: RuntimeContext,
    /// The validated manifest.
    pub manifest: ExtensionManifest,
}

impl ExtensionContext {
    /// Package root.
    pub fn root(&self) -> &std::path::Path {
        &self.runtime.root
    }

    /// Writable data directory for this extension.
    pub fn data_dir(&self) -> &std::path::Path {
        &self.runtime.data_root
    }

    /// Extension id.
    pub fn id(&self) -> &str {
        &self.runtime.extension
    }
}

/// Author-facing extension interface.
#[async_trait::async_trait]
pub trait Extension: Send + Sync {
    /// The extension manifest, schema 2.0.
    fn manifest(&self) -> ExtensionManifest;

    /// Start and return contributions.
    async fn start(&self, ctx: &ExtensionContext) -> Result<Vec<Contribution>>;

    /// Invoke one contribution.
    async fn invoke(&self, call: &Call, ctx: &InvokeContext) -> Result<Value>;

    /// Capability handlers registered by this activation, keyed by the handler
    /// id declared in the manifest's `capability-provider` contributions.
    fn capability_handlers(&self) -> Vec<crate::NamedCapabilityHandler> {
        Vec::new()
    }

    /// Shut down.
    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }
}

/// Adapt an author Extension into the low-level Runtime interface.
pub struct ExtensionRuntime<E> {
    extension: E,
    kind: String,
    root: PathBuf,
    manifest: ExtensionManifest,
}

impl<E: Extension> ExtensionRuntime<E> {
    /// Wrap an extension, deriving the runtime kind from its manifest.
    pub fn new(extension: E, root: PathBuf) -> Result<Self> {
        let manifest = extension.manifest();
        let kind = manifest.runtime_kind().to_string();
        Ok(Self {
            extension,
            kind,
            root,
            manifest,
        })
    }

    /// The validated manifest.
    pub fn manifest(&self) -> &ExtensionManifest {
        &self.manifest
    }

    /// The package root.
    pub fn root(&self) -> &std::path::Path {
        &self.root
    }

    /// Start the extension with a context built from its manifest.
    pub async fn start(&self) -> Result<Vec<Contribution>> {
        let ctx = RuntimeContext {
            extension: self.manifest.id().as_str().to_string(),
            root: self.root.clone(),
            data_root: self.root.join("data"),
        };
        <Self as Runtime>::start(self, &ctx).await
    }

    /// Invoke one contribution id as a tool.
    pub async fn invoke_id(&self, id: &str, input: Value) -> Result<Value> {
        self.invoke_contribution("tool", id, input).await
    }

    /// Invoke one contribution with an explicit kind.
    pub async fn invoke_contribution(&self, kind: &str, id: &str, input: Value) -> Result<Value> {
        <Self as Runtime>::invoke(
            self,
            &ContributionRef {
                kind: kind.to_string(),
                id: id.to_string(),
            },
            input,
            &InvokeContext {
                correlation: "sdk-call".to_string(),
                timeout_ms: 30_000,
            },
        )
        .await
    }
}

impl<E: Extension> ExtensionRuntime<E> {
    /// Capability handlers this extension registered for its activation.
    pub fn capability_handlers(&self) -> Vec<crate::NamedCapabilityHandler> {
        self.extension.capability_handlers()
    }

    /// Describe one registered handler after validating its descriptors.
    pub async fn describe_capability_handler(
        &self,
        handler: &str,
    ) -> Result<Vec<capability::CapabilityDescriptor>> {
        let registered = self.capability_handlers();
        let found = registered
            .iter()
            .find(|item| item.handler == handler)
            .ok_or_else(|| {
                runtime_error(format!("capability handler {handler:?} is not registered"))
            })?;
        let descriptors = found.implementation.descriptors();
        for descriptor in &descriptors {
            capability::descriptor::validate_descriptor(descriptor)
                .map_err(|error| runtime_error(error.to_string()))?;
        }
        Ok(descriptors)
    }

    /// Invoke one capability handler with a bounded event sink.
    pub async fn invoke_capability(
        &self,
        handler: &str,
        call: crate::CapabilityInvocation,
        context: crate::ExtensionInvocationContext,
        events: crate::CapabilityEventSink,
    ) -> Result<capability::CapabilityOutput> {
        let registered = self.capability_handlers();
        let found = registered
            .iter()
            .find(|item| item.handler == handler)
            .ok_or_else(|| {
                runtime_error(format!("capability handler {handler:?} is not registered"))
            })?;
        let result = found
            .implementation
            .invoke(call, context, events.clone())
            .await;
        match result {
            Ok(output) => {
                if !events.inner().has_terminal() {
                    let _ = events.completed(output.clone());
                }
                Ok(output)
            }
            Err(error) => {
                if !events.inner().has_terminal() {
                    let _ = events.inner().failed(
                        error.code.clone(),
                        error.message.clone(),
                        error.retryable,
                    );
                }
                Err(crate::capability_provider::handler_error(error))
            }
        }
    }

    /// Forward cancellation to one exact handler invocation.
    pub async fn cancel_capability(
        &self,
        handler: &str,
        invocation: capability::InvocationId,
    ) -> Result<()> {
        let registered = self.capability_handlers();
        let found = registered
            .iter()
            .find(|item| item.handler == handler)
            .ok_or_else(|| {
                runtime_error(format!("capability handler {handler:?} is not registered"))
            })?;
        found
            .implementation
            .cancel(invocation)
            .await
            .map_err(crate::capability_provider::handler_error)
    }
}

#[async_trait::async_trait]
impl<E: Extension> Runtime for ExtensionRuntime<E> {
    fn kind(&self) -> &str {
        &self.kind
    }

    async fn start(&self, ctx: &RuntimeContext) -> Result<Vec<Contribution>> {
        if ctx.root != self.root {
            return Err(runtime_error(
                "extension runtime root does not match its context",
            ));
        }
        if ctx.extension != self.manifest.id().as_str() {
            return Err(runtime_error(
                "extension runtime id does not match its manifest",
            ));
        }
        self.extension
            .start(&ExtensionContext {
                runtime: ctx.clone(),
                manifest: self.manifest.clone(),
            })
            .await
    }

    async fn invoke(
        &self,
        contribution: &ContributionRef,
        input: Value,
        ctx: &InvokeContext,
    ) -> Result<Value> {
        self.extension
            .invoke(
                &Call {
                    contribution: contribution.clone(),
                    input,
                },
                ctx,
            )
            .await
    }

    async fn shutdown(&self) -> Result<()> {
        self.extension.shutdown().await
    }
}

/// Small in-process harness for an SDK extension.
pub struct TestHarness<E> {
    runtime: ExtensionRuntime<E>,
}

impl<E: Extension> TestHarness<E> {
    /// Build a harness around one extension and package root.
    pub fn new(extension: E, root: PathBuf) -> Result<Self> {
        Ok(Self {
            runtime: ExtensionRuntime::new(extension, root)?,
        })
    }

    /// The adapter under test.
    pub fn runtime(&self) -> &ExtensionRuntime<E> {
        &self.runtime
    }

    /// Start the extension.
    pub async fn start(&self) -> Result<Vec<Contribution>> {
        self.runtime.start().await
    }

    /// Invoke a tool by contribution id.
    pub async fn invoke(&self, id: &str, input: Value) -> Result<Value> {
        self.runtime.invoke_id(id, input).await
    }

    /// Invoke a contribution with an explicit kind.
    pub async fn invoke_contribution(&self, kind: &str, id: &str, input: Value) -> Result<Value> {
        self.runtime.invoke_contribution(kind, id, input).await
    }

    /// Capability handlers this extension registered.
    pub fn capability_handlers(&self) -> Vec<crate::NamedCapabilityHandler> {
        self.runtime.capability_handlers()
    }

    /// Describe one capability handler.
    pub async fn describe_capability_handler(
        &self,
        handler: &str,
    ) -> Result<Vec<capability::CapabilityDescriptor>> {
        self.runtime.describe_capability_handler(handler).await
    }

    /// Invoke one capability handler.
    pub async fn invoke_capability(
        &self,
        handler: &str,
        call: crate::CapabilityInvocation,
        context: crate::ExtensionInvocationContext,
        events: crate::CapabilityEventSink,
    ) -> Result<capability::CapabilityOutput> {
        self.runtime
            .invoke_capability(handler, call, context, events)
            .await
    }

    /// Cancel one capability invocation.
    pub async fn cancel_capability(
        &self,
        handler: &str,
        invocation: capability::InvocationId,
    ) -> Result<()> {
        self.runtime.cancel_capability(handler, invocation).await
    }

    /// Shut the extension down.
    pub async fn shutdown(&self) -> Result<()> {
        <ExtensionRuntime<E> as Runtime>::shutdown(&self.runtime).await
    }
}
