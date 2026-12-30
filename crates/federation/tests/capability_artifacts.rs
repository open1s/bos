//! Federated capability artifacts and remote cancellation.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use capability::artifact::{ArtifactService, ArtifactUploadMeta};
use capability::composition::{Binding, Budgets, ResolvedCapability, ResolvedComposition};
use capability::{
    CapabilityCall, CapabilityDescriptor, CapabilityError, CapabilityId, CapabilityKind,
    CapabilityOutput, CapabilityProvider, InvocationContext, InvocationId, NodeId, Principal,
    ProviderHealth, ProviderId, ProviderKind, VersionSource, WorkspaceId, WorkspaceRuntime,
};
use federation::{FederationNode, InMemoryNetwork, NodeIdentity};
use semver::Version;
use serde_json::json;

fn identity(seed: u8) -> NodeIdentity {
    NodeIdentity::from_seed([seed; 32])
}

fn context(workspace: &str, invocation: &str) -> InvocationContext {
    let mut context = InvocationContext::local(
        InvocationId::new(invocation),
        Principal::Local {
            session: "session".to_string(),
            preset: "preset".to_string(),
        },
        WorkspaceId::new(workspace).expect("workspace"),
    );
    context.deadline = Some(std::time::Instant::now() + Duration::from_secs(5));
    context
}

fn capability() -> CapabilityId {
    CapabilityId::new("builtin", "slow").expect("capability")
}

fn descriptor() -> CapabilityDescriptor {
    CapabilityDescriptor::new(
        capability(),
        CapabilityKind::Tool,
        Version::new(1, 0, 0),
        VersionSource::Declared,
    )
    .with_display_name("Slow")
    .with_description("Slow capability")
    .with_input_schema(json!({"type": "object", "properties": {}}))
    .with_output(capability::OutputContract {
        content_types: vec!["text/plain".to_string()],
        schema: None,
    })
    .with_supports(capability::FeatureSet {
        streaming: false,
        cancellation: true,
        progress: false,
        jobs: false,
    })
}

struct SlowProvider {
    provider: ProviderId,
    descriptor: CapabilityDescriptor,
    cancels: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait]
impl CapabilityProvider for SlowProvider {
    fn id(&self) -> &ProviderId {
        &self.provider
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Builtin
    }

    async fn describe(&self) -> Result<Vec<CapabilityDescriptor>, CapabilityError> {
        Ok(vec![self.descriptor.clone()])
    }

    async fn invoke(&self, _call: CapabilityCall<'_>) -> Result<CapabilityOutput, CapabilityError> {
        tokio::time::sleep(Duration::from_secs(10)).await;
        Ok(CapabilityOutput::text("done"))
    }

    async fn cancel(&self, invocation: &InvocationId) -> Result<(), CapabilityError> {
        self.cancels.lock().unwrap().push(invocation.to_string());
        Ok(())
    }

    async fn health(&self) -> ProviderHealth {
        ProviderHealth::Available
    }
}

fn slow_runtime(cancels: Arc<std::sync::Mutex<Vec<String>>>) -> Arc<WorkspaceRuntime> {
    let descriptor = descriptor();
    let provider: Arc<dyn CapabilityProvider> = Arc::new(SlowProvider {
        provider: ProviderId::builtin(),
        descriptor: descriptor.clone(),
        cancels,
    });
    let plan = ResolvedComposition {
        id: "compose:peer".into(),
        version: Version::new(1, 0, 0),
        workspace: WorkspaceId::new("ws:peer").expect("workspace"),
        capabilities: vec![ResolvedCapability {
            descriptor,
            binding: Binding::Local {
                provider: ProviderId::builtin(),
            },
            decision: None,
        }],
        skipped: Vec::new(),
        budgets: Budgets::default(),
    };
    Arc::new(WorkspaceRuntime::instantiate(plan, &[provider]).expect("runtime"))
}

struct Pair {
    caller: Arc<FederationNode>,
    _provider: Arc<FederationNode>,
    provider_id: NodeId,
    caller_id: NodeId,
    provider_peers: Arc<std::sync::RwLock<federation::PeerStore>>,
    cancels: Arc<std::sync::Mutex<Vec<String>>>,
    artifacts: ArtifactService,
    _tasks: Vec<tokio::task::JoinHandle<()>>,
}

async fn pair() -> Pair {
    let network = Arc::new(InMemoryNetwork::new());
    let caller_identity = identity(41);
    let provider_identity = identity(42);
    let caller_id = caller_identity.node_id();
    let provider_id = provider_identity.node_id();
    let (caller_transport, caller_inbox) = network.join(caller_id.clone());
    let (provider_transport, provider_inbox) = network.join(provider_id.clone());
    let cancels = Arc::new(std::sync::Mutex::new(Vec::new()));
    let artifacts = ArtifactService::new();
    let provider = Arc::new(
        FederationNode::new(provider_identity, Arc::new(provider_transport))
            .with_runtime(slow_runtime(Arc::clone(&cancels)))
            .with_capability_artifacts(artifacts.clone()),
    );
    let caller = Arc::new(FederationNode::new(
        caller_identity,
        Arc::new(caller_transport),
    ));
    let tasks = vec![caller.start(caller_inbox), provider.start(provider_inbox)];
    let now = capability::unix_ms();
    {
        let store = caller.peers();
        let mut store = store.write().unwrap();
        store.enroll(provider_id.clone(), now, None);
        store
            .grant(&provider_id, capability(), now, None)
            .expect("grant");
    }
    let provider_peers = provider.peers();
    {
        let mut store = provider_peers.write().unwrap();
        store.enroll(caller_id.clone(), now, None);
        store
            .grant(&caller_id, capability(), now, None)
            .expect("grant");
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    Pair {
        caller,
        _provider: provider,
        provider_id,
        caller_id,
        provider_peers,
        cancels,
        artifacts,
        _tasks: tasks,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_granted_peer_fetches_a_verified_artifact_and_revocation_denies_it() {
    let pair = pair().await;
    let owner = context("ws:provider", "inv:owner");
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend_from_slice(b"federated image bytes");
    let reference = pair
        .artifacts
        .put_bytes(
            ArtifactUploadMeta::new("image/png").with_format("png"),
            &bytes,
            &owner,
        )
        .expect("upload");
    pair.artifacts
        .grant_remote(
            &reference.id,
            pair.caller_id.clone(),
            capability::unix_ms() + 60_000,
            &owner,
        )
        .expect("grant");

    let caller_context = context("ws:caller", "inv:fetch");
    let read = pair
        .caller
        .fetch_artifact(&pair.provider_id, &reference, &caller_context)
        .await
        .expect("fetch");
    assert_eq!(read, bytes);

    // A wrong expected digest fails integrity verification.
    let mut tampered = reference.clone();
    tampered.digest.as_mut().unwrap().value = "0".repeat(64);
    let error = pair
        .caller
        .fetch_artifact(&pair.provider_id, &tampered, &caller_context)
        .await;
    assert!(matches!(error, Err(CapabilityError::ProviderFailed { .. })));

    // The provider explicitly revokes the peer: the read is denied.
    assert!(pair.provider_peers.write().unwrap().revoke(&pair.caller_id));
    let error = pair
        .caller
        .fetch_artifact(&pair.provider_id, &reference, &caller_context)
        .await;
    assert!(matches!(error, Err(CapabilityError::Denied { .. })));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_cancellation_reaches_the_peer_provider_invocation() {
    let pair = pair().await;
    let context = context("ws:caller", "inv:cancel");
    let token = context.cancel.clone();
    let caller = Arc::clone(&pair.caller);
    let provider_id = pair.provider_id.clone();
    let capability = capability();
    let handle = tokio::spawn(async move {
        caller
            .invoke(&provider_id, &capability, json!({}), &context)
            .await
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    token.cancel();
    let outcome = handle.await.expect("join");
    assert!(matches!(outcome, Err(CapabilityError::Cancelled)));
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(pair.cancels.lock().unwrap().len(), 1);
}
