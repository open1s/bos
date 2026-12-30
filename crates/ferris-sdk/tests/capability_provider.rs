//! Typed capability-authoring contract.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use capability::artifact::{ArtifactService, ArtifactUploadMeta};
use capability::context::{InvocationContext, InvocationId, Principal};
use capability::descriptor::{
    CapabilityDescriptor, FeatureSet, InvocationLimits, OutputContract, Permission, Risk,
    Visibility,
};
use capability::events::EventSink;
use capability::id::{CapabilityId, CapabilityKind, VersionSource, WorkspaceId};
use capability::provider::CapabilityOutput;
use ferris_sdk::capability_provider::{
    CapabilityEventSink, CapabilityHandler, CapabilityInvocation, ExtensionCapabilityError,
    ExtensionInvocationContext, NamedCapabilityHandler, ProviderDescriptor,
    validate_handler_binding,
};
use ferris_sdk::prelude::*;
use semver::Version;
use serde_json::json;

struct ImageHandler {
    descriptors: Vec<CapabilityDescriptor>,
    cancels: Mutex<Vec<String>>,
    invocations: AtomicUsize,
}

impl ImageHandler {
    fn new() -> Self {
        let descriptor = CapabilityDescriptor::new(
            CapabilityId::new("image", "ai.image.generate").unwrap(),
            CapabilityKind::Tool,
            Version::new(1, 0, 0),
            VersionSource::Declared,
        )
        .with_display_name("Generate image")
        .with_description("Generate an image artifact")
        .with_input_schema(json!({
            "type": "object",
            "properties": { "prompt": { "type": "string" } },
            "required": ["prompt"],
            "additionalProperties": false
        }))
        .with_output(OutputContract {
            content_types: vec!["image/png".to_string()],
            schema: None,
        })
        .with_permissions(vec![Permission::new("network.http")])
        .with_risk(Risk::Medium)
        .with_limits(InvocationLimits {
            timeout_ms: Some(5_000),
            max_input_bytes: Some(4096),
            max_output_bytes: Some(1_048_576),
            max_concurrency: Some(2),
        })
        .with_supports(FeatureSet {
            streaming: true,
            cancellation: true,
            progress: true,
            jobs: false,
        })
        .with_surface(capability::SurfaceName::new("generate_image"))
        .with_visibility(Visibility::Granted);
        Self {
            descriptors: vec![descriptor],
            cancels: Mutex::new(Vec::new()),
            invocations: AtomicUsize::new(0),
        }
    }
}

#[async_trait::async_trait]
impl CapabilityHandler for ImageHandler {
    fn descriptors(&self) -> Vec<CapabilityDescriptor> {
        self.descriptors.clone()
    }

    async fn invoke(
        &self,
        call: CapabilityInvocation,
        context: ExtensionInvocationContext,
        events: CapabilityEventSink,
    ) -> std::result::Result<CapabilityOutput, ExtensionCapabilityError> {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        events
            .started()
            .map_err(|error| ExtensionCapabilityError::failed(error.to_string()))?;
        events
            .progress(Some(0.5), Some(1), Some(2), Some("half"))
            .map_err(|error| ExtensionCapabilityError::failed(error.to_string()))?;
        let prompt = call
            .input
            .get("prompt")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| ExtensionCapabilityError::invalid("prompt is required"))?;
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(prompt.as_bytes());
        let artifact = context
            .upload_artifact(
                ArtifactUploadMeta::new("image/png")
                    .with_format("png")
                    .with_display_name("generated.png"),
                &bytes,
            )
            .map_err(|error| ExtensionCapabilityError::failed(error.to_string()))?;
        events
            .artifact(artifact.clone())
            .map_err(|error| ExtensionCapabilityError::failed(error.to_string()))?;
        Ok(CapabilityOutput::artifact(artifact))
    }

    async fn cancel(
        &self,
        invocation: InvocationId,
    ) -> std::result::Result<(), ExtensionCapabilityError> {
        self.cancels.lock().unwrap().push(invocation.to_string());
        Ok(())
    }
}

struct ImageExtension {
    handler: Arc<ImageHandler>,
}

#[async_trait::async_trait]
impl Extension for ImageExtension {
    fn manifest(&self) -> ExtensionManifest {
        ManifestBuilder::new("com.example.images", "Images", "1.0.0", "Images")
            .runtime("process")
            .capability("network.http")
            .contribution(ContributionSpec::capability_provider(
                "image",
                "image",
                "providers/image.json",
            ))
            .build()
            .expect("manifest")
    }

    async fn start(&self, _ctx: &ExtensionContext) -> Result<Vec<Contribution>> {
        Ok(vec![
            ContributionSpec::capability_provider("image", "image", "providers/image.json")
                .into_contribution(json!({})),
        ])
    }

    async fn invoke(&self, call: &Call, _ctx: &InvokeContext) -> Result<Value> {
        Ok(call.input.clone())
    }

    fn capability_handlers(&self) -> Vec<NamedCapabilityHandler> {
        vec![NamedCapabilityHandler::new(
            "image",
            Arc::clone(&self.handler) as Arc<dyn CapabilityHandler>,
        )]
    }
}

#[test]
fn provider_descriptor_validates_and_rejects_broadening() {
    let handler = ImageHandler::new();
    let descriptor = ProviderDescriptor::new("image", handler.descriptors())
        .with_display_name("Image")
        .with_description("Image generation");
    let json = descriptor.to_json_pretty().expect("serialize");
    let parsed = ProviderDescriptor::parse(&json).expect("parse");
    assert_eq!(parsed, descriptor);
    assert!(parsed.validate_for_contribution("image").is_ok());
    assert!(parsed.validate_for_contribution("video").is_err());

    let mut wrong_provider = descriptor.clone();
    wrong_provider.capabilities[0].id = CapabilityId::new("video", "ai.image.generate").unwrap();
    assert!(wrong_provider.validate().is_err());

    let mut broadened = descriptor.clone();
    broadened.capabilities[0].limits.max_output_bytes = Some(0);
    assert!(broadened.validate().is_err());

    let mut deep_schema = descriptor.clone();
    let mut schema = json!({});
    for _ in 0..40 {
        schema = json!({ "properties": schema });
    }
    deep_schema.capabilities[0].input_schema = schema;
    assert!(deep_schema.validate().is_err());
}

#[test]
fn handler_binding_requires_exact_declared_handlers() {
    let handler = Arc::new(ImageHandler::new());
    let registered = vec![NamedCapabilityHandler::new(
        "image",
        handler as Arc<dyn CapabilityHandler>,
    )];
    validate_handler_binding(&["image".to_string()], &registered).expect("bound");
    assert!(validate_handler_binding(&["video".to_string()], &registered).is_err());
    assert!(validate_handler_binding(&[], &registered).is_err());
    let duplicate = vec![
        NamedCapabilityHandler::new("image", Arc::new(ImageHandler::new())),
        NamedCapabilityHandler::new("image", Arc::new(ImageHandler::new())),
    ];
    assert!(validate_handler_binding(&["image".to_string()], &duplicate).is_err());
}

#[test]
fn the_declaration_builder_emits_a_capability_provider_contribution() {
    let spec =
        ferris_sdk::CapabilityProviderDeclaration::new("image", "image", "providers/image.json")
            .contribution();
    assert_eq!(spec.kind, kinds::CAPABILITY_PROVIDER);
    assert_eq!(spec.id, "image");
    let payload = spec.payload.expect("payload");
    assert_eq!(
        payload.get("handler").and_then(toml::Value::as_str),
        Some("image")
    );
    assert_eq!(
        payload.get("descriptor").and_then(toml::Value::as_str),
        Some("providers/image.json")
    );
    assert_eq!(
        payload.get("protocol").and_then(toml::Value::as_str),
        Some("1")
    );
}

#[tokio::test]
async fn a_typed_handler_runs_with_events_and_authorized_artifacts() {
    let handler = Arc::new(ImageHandler::new());
    let harness = TestHarness::new(
        ImageExtension {
            handler: Arc::clone(&handler),
        },
        std::path::PathBuf::from("/tmp/images"),
    )
    .expect("harness");
    harness.start().await.expect("start");
    validate_handler_binding(&["image".to_string()], &harness.capability_handlers())
        .expect("binding");
    let described = harness
        .describe_capability_handler("image")
        .await
        .expect("describe");
    assert_eq!(described, handler.descriptors());

    let service = ArtifactService::new();
    let workspace = WorkspaceId::new("ws:test").unwrap();
    let host_context = InvocationContext::local(
        InvocationId::new("inv:sdk"),
        Principal::Local {
            session: "session".to_string(),
            preset: "preset".to_string(),
        },
        workspace.clone(),
    );
    let context = ExtensionInvocationContext::new(
        InvocationId::new("inv:sdk"),
        "ws:test",
        "local:session:preset",
        "image/ai.image.generate",
        None,
    )
    .with_host_context(host_context)
    .with_artifacts(service.clone());
    let sink = EventSink::new(InvocationId::new("inv:sdk"));
    let events = CapabilityEventSink::new(sink.clone());
    let output = harness
        .invoke_capability(
            "image",
            CapabilityInvocation {
                capability: described[0].id.clone(),
                operation: None,
                input: json!({ "prompt": "a cat" }),
            },
            context,
            events,
        )
        .await
        .expect("invocation");
    let artifact = match &output.content[0] {
        capability::CapabilityContent::Artifact { artifact } => artifact.clone(),
        other => panic!("expected artifact content, got {other:?}"),
    };
    assert_eq!(artifact.media_type, "image/png");
    assert_eq!(handler.invocations.load(Ordering::SeqCst), 1);
    let events = sink.all_events();
    assert!(matches!(
        events[0].event,
        capability::InvocationEvent::Started
    ));
    assert!(matches!(
        events[1].event,
        capability::InvocationEvent::Progress { .. }
    ));
    assert!(matches!(
        events[2].event,
        capability::InvocationEvent::ArtifactAvailable { .. }
    ));
    assert!(matches!(
        events.last().unwrap().event,
        capability::InvocationEvent::Completed { .. }
    ));
    assert_eq!(
        events
            .iter()
            .filter(|record| record.event.is_terminal())
            .count(),
        1
    );
    let read = service
        .read_bytes(
            &artifact.id,
            &InvocationContext::local(
                InvocationId::new("inv:read"),
                Principal::Local {
                    session: "session".to_string(),
                    preset: "preset".to_string(),
                },
                workspace,
            ),
        )
        .expect("authorized read");
    assert_eq!(read, b"\x89PNG\r\n\x1a\na cat");

    harness
        .cancel_capability("image", InvocationId::new("inv:sdk"))
        .await
        .expect("cancel");
    assert_eq!(
        *handler.cancels.lock().unwrap(),
        vec!["inv:sdk".to_string()]
    );
    harness.shutdown().await.expect("shutdown");
}
