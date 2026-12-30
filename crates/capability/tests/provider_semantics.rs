//! Event, job, cancellation and artifact semantics.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use capability::artifact::{ArtifactError, ArtifactQuotas, ArtifactService, ArtifactUploadMeta};
use capability::composition::{Binding, Budgets, ResolvedCapability, ResolvedComposition};
use capability::descriptor::{CapabilityDescriptor, FeatureSet, InvocationLimits, OutputContract};
use capability::events::{EventError, EventLimits, EventSink, InvocationEvent};
use capability::id::{CapabilityId, CapabilityKind, ProviderId, VersionSource, WorkspaceId};
use capability::jobs::{JobLimits, JobManager, JobState};
use capability::provider::{
    CapabilityCall, CapabilityContent, CapabilityOutput, CapabilityProvider, ProviderHealth,
    ProviderKind,
};
use capability::{CapabilityError, InvocationContext, InvocationId, Principal, WorkspaceRuntime};
use semver::Version;
use serde_json::json;

#[derive(Default)]
struct SlowState {
    cancels: Mutex<Vec<String>>,
    invocations: AtomicUsize,
}

struct SlowProvider {
    id: ProviderId,
    state: Arc<SlowState>,
    delay_ms: u64,
    events: bool,
}

#[async_trait]
impl CapabilityProvider for SlowProvider {
    fn id(&self) -> &ProviderId {
        &self.id
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::Ferris
    }

    async fn describe(&self) -> Result<Vec<CapabilityDescriptor>, CapabilityError> {
        Ok(Vec::new())
    }

    async fn invoke(&self, _call: CapabilityCall<'_>) -> Result<CapabilityOutput, CapabilityError> {
        self.state.invocations.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
        Ok(CapabilityOutput::text("done"))
    }

    async fn invoke_with_events(
        &self,
        _call: CapabilityCall<'_>,
        events: &EventSink,
    ) -> Result<CapabilityOutput, CapabilityError> {
        self.state.invocations.fetch_add(1, Ordering::SeqCst);
        if self.events {
            let _ = events.started();
            for step in 0..64 {
                let _ = events.progress(
                    Some(step as f64 / 64.0),
                    Some(step),
                    Some(64),
                    Some("steps"),
                    Some("working"),
                );
            }
        }
        tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
        let output = CapabilityOutput::text("done");
        if self.events {
            let _ = events.completed(output.clone());
        }
        Ok(output)
    }

    async fn cancel(&self, invocation: &InvocationId) -> Result<(), CapabilityError> {
        self.state
            .cancels
            .lock()
            .unwrap()
            .push(invocation.to_string());
        Ok(())
    }

    async fn health(&self) -> ProviderHealth {
        ProviderHealth::Available
    }
}

fn workspace() -> WorkspaceId {
    WorkspaceId::new("ws:test").unwrap()
}

fn context(invocation: &str) -> InvocationContext {
    InvocationContext::local(
        InvocationId::new(invocation),
        Principal::Local {
            session: "session".to_string(),
            preset: "preset".to_string(),
        },
        workspace(),
    )
}

fn plan(provider: ProviderId, id: CapabilityId) -> ResolvedComposition {
    ResolvedComposition {
        id: "compose:test".into(),
        version: Version::new(1, 0, 0),
        workspace: workspace(),
        capabilities: vec![ResolvedCapability {
            descriptor: CapabilityDescriptor::new(
                id,
                CapabilityKind::Tool,
                Version::new(1, 0, 0),
                VersionSource::Declared,
            )
            .with_output(OutputContract::json())
            .with_supports(FeatureSet {
                streaming: true,
                cancellation: true,
                progress: true,
                jobs: true,
            })
            .with_limits(InvocationLimits {
                timeout_ms: None,
                max_input_bytes: None,
                max_output_bytes: None,
                max_concurrency: None,
            }),
            binding: Binding::Local { provider },
            decision: None,
        }],
        skipped: Vec::new(),
        budgets: Budgets::default(),
    }
}

fn make_runtime(provider: Arc<SlowProvider>) -> (Arc<WorkspaceRuntime>, CapabilityId) {
    let id: CapabilityId = format!("{}/slow", provider.id.as_str()).parse().unwrap();
    let runtime = WorkspaceRuntime::instantiate(
        plan(provider.id.clone(), id.clone()),
        &[provider as Arc<dyn CapabilityProvider>],
    )
    .expect("workspace");
    (Arc::new(runtime), id)
}

#[test]
fn bounded_events_are_ordered_coalesced_and_keep_one_terminal() {
    let sink = EventSink::with_limits(
        InvocationId::new("inv:events"),
        EventLimits {
            max_events: 4,
            max_bytes: 4096,
            max_event_bytes: 2048,
        },
        Default::default(),
    );
    assert_eq!(sink.started().unwrap(), 1);
    for step in 0..10 {
        let _ = sink.progress(
            Some(step as f64 / 10.0),
            Some(step),
            Some(10),
            Some("steps"),
            Some("work"),
        );
    }
    assert!(sink.buffered_events() <= 4);
    assert!(sink.coalesced() >= 9);
    assert_eq!(sink.last_sequence(), 2);
    let terminal = sink.completed(CapabilityOutput::text("ok")).unwrap();
    assert_eq!(terminal, 3);
    assert!(sink.has_terminal());
    assert_eq!(
        sink.completed(CapabilityOutput::text("again")),
        Err(EventError::TerminalAlreadyEmitted)
    );
    let events = sink.all_events();
    assert!(
        events
            .windows(2)
            .all(|pair| pair[0].sequence < pair[1].sequence)
    );
    assert_eq!(
        events
            .iter()
            .filter(|record| record.event.is_terminal())
            .count(),
        1
    );
    assert!(matches!(
        events.last().unwrap().event,
        InvocationEvent::Completed { .. }
    ));

    let tiny = EventSink::with_limits(
        InvocationId::new("inv:tiny"),
        EventLimits {
            max_events: 2,
            max_bytes: 1024,
            max_event_bytes: 128,
        },
        Default::default(),
    );
    assert!(matches!(
        tiny.output_chunk(0, "image/png", vec![7u8; 512]),
        Err(EventError::TooLarge { .. })
    ));
    assert!(matches!(
        tiny.emit(InvocationEvent::Warning {
            code: "BAD".to_string(),
            message: "no".to_string(),
        }),
        Err(EventError::Invalid { .. })
    ));
}

#[tokio::test]
async fn workspace_cancellation_and_deadline_cancel_the_exact_invocation() {
    let state = Arc::new(SlowState::default());
    let provider = Arc::new(SlowProvider {
        id: ProviderId::new("ferris:test:slow"),
        state: Arc::clone(&state),
        delay_ms: 5_000,
        events: true,
    });
    let (runtime, id) = make_runtime(provider);

    let cancel_context = context("inv:cancel");
    let token = cancel_context.cancel.clone();
    let handle = {
        let runtime = Arc::clone(&runtime);
        let id = id.clone();
        tokio::spawn(async move { runtime.invoke(&id, json!({}), &cancel_context).await })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    token.cancel();
    let outcome = handle.await.unwrap();
    assert!(matches!(outcome, Err(CapabilityError::Cancelled)));
    assert_eq!(state.cancels.lock().unwrap().len(), 1);

    let sink = EventSink::new(InvocationId::new("inv:deadline"));
    let mut deadline_context = context("inv:deadline");
    deadline_context.deadline = Some(std::time::Instant::now() + Duration::from_millis(30));
    let outcome = runtime
        .invoke_with_events(&id, None, json!({}), &deadline_context, &sink)
        .await;
    assert!(matches!(outcome, Err(CapabilityError::Timeout { .. })));
    assert_eq!(state.cancels.lock().unwrap().len(), 2);
    assert!(matches!(sink.terminal(), Some(InvocationEvent::TimedOut)));
    assert_eq!(
        sink.all_events()
            .iter()
            .filter(|record| record.event.is_terminal())
            .count(),
        1
    );
    assert!(sink.coalesced() > 0);
}

#[tokio::test]
async fn a_job_tracks_events_result_cancellation_and_authorization() {
    let state = Arc::new(SlowState::default());
    let provider = Arc::new(SlowProvider {
        id: ProviderId::new("ferris:test:slow"),
        state: Arc::clone(&state),
        delay_ms: 40,
        events: true,
    });
    let (runtime, id) = make_runtime(provider);
    let manager = Arc::new(JobManager::with_limits(JobLimits {
        max_jobs: 2,
        retention_ms: 1_000,
        ..JobLimits::default()
    }));
    let owner = context("inv:job");
    let job = manager
        .submit(
            Arc::clone(&runtime),
            id.clone(),
            None,
            json!({}),
            owner.clone(),
        )
        .expect("submitted");
    assert!(matches!(
        manager.output(&job, &owner),
        Err(CapabilityError::JobNotReady { .. })
    ));
    assert!(manager.wait(&job, Duration::from_secs(2)).await);
    let result = manager.result(&job, &owner).expect("result");
    assert_eq!(result.status.state, JobState::Completed);
    assert_eq!(result.output, Some(CapabilityOutput::text("done")));
    let events = manager.events_since(&job, 0, &owner).expect("events");
    assert!(!events.is_empty());
    assert_eq!(
        events
            .iter()
            .filter(|record| record.event.is_terminal())
            .count(),
        1
    );
    let cursor = events.last().unwrap().sequence;
    assert!(
        manager
            .events_since(&job, cursor, &owner)
            .unwrap()
            .is_empty()
    );

    let other = InvocationContext::local(
        InvocationId::new("inv:other"),
        Principal::Remote {
            node: capability::NodeId::new("node-x").unwrap(),
        },
        workspace(),
    );
    assert!(matches!(
        manager.status(&job, &other),
        Err(CapabilityError::Denied { .. })
    ));
    assert!(matches!(
        manager.events_since(&job, 0, &other),
        Err(CapabilityError::Denied { .. })
    ));

    let provider_cancel = Arc::new(SlowProvider {
        id: ProviderId::new("ferris:test:slow"),
        state: Arc::clone(&state),
        delay_ms: 5_000,
        events: true,
    });
    let (slow_runtime, slow_id) = make_runtime(provider_cancel);
    let cancel_context = context("inv:job-cancel");
    let job = manager
        .submit(
            slow_runtime,
            slow_id,
            None,
            json!({}),
            cancel_context.clone(),
        )
        .expect("submitted");
    tokio::time::sleep(Duration::from_millis(20)).await;
    let status = manager.cancel(&job, &cancel_context).expect("cancel");
    assert!(status.cancel_requested);
    assert!(manager.wait(&job, Duration::from_secs(2)).await);
    let result = manager.result(&job, &cancel_context).unwrap();
    assert_eq!(result.status.state, JobState::Cancelled);
    assert!(matches!(
        manager.output(&job, &cancel_context),
        Err(CapabilityError::Cancelled)
    ));

    let _ = manager.sweep(capability::unix_ms() + 60_000);
}

fn local_ctx(invocation: &str, workspace: &str) -> InvocationContext {
    InvocationContext::local(
        InvocationId::new(invocation),
        Principal::Local {
            session: "s".to_string(),
            preset: "p".to_string(),
        },
        WorkspaceId::new(workspace).unwrap(),
    )
}

fn png_bytes() -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    bytes
}

#[test]
fn artifacts_stream_resume_authorize_expire_and_collect() {
    let service = ArtifactService::new();
    let ctx = local_ctx("inv:artifact", "ws:a");
    let bytes = png_bytes();

    let mut upload = service
        .begin_upload(
            ArtifactUploadMeta::new("image/png")
                .with_format("png")
                .with_display_name("cat.png"),
            &ctx,
        )
        .expect("begin");
    let first = bytes.len() / 2;
    upload.append(&bytes[..first]).expect("append");
    let id = upload.id().clone();
    drop(upload);
    let mut resumed = service.resume_upload(&id, &ctx).expect("resume");
    assert_eq!(resumed.offset(), first as u64);
    resumed.append(&bytes[first..]).expect("append");
    let reference = resumed.finish().expect("finish");
    assert_eq!(reference.media_type, "image/png");
    assert_eq!(reference.size_bytes, Some(bytes.len() as u64));
    assert!(reference.digest.is_some());
    assert_eq!(reference.display_name.as_deref(), Some("cat.png"));
    assert!(reference.provenance.is_some());

    let mut download = service
        .open_download(&reference.id, &ctx)
        .expect("download");
    let mut read = Vec::new();
    while let Some(chunk) = download.read_chunk(4).expect("chunk") {
        read.extend_from_slice(&chunk);
    }
    assert_eq!(read, bytes);
    assert!(!download.verified());
    assert_eq!(service.read_bytes(&reference.id, &ctx).unwrap(), bytes);

    let other = local_ctx("inv:other", "ws:b");
    assert!(matches!(
        service.read_bytes(&reference.id, &other),
        Err(ArtifactError::Unauthorized { .. })
    ));
    let remote = InvocationContext::local(
        InvocationId::new("inv:remote"),
        Principal::Remote {
            node: capability::NodeId::new("peer-a").unwrap(),
        },
        workspace(),
    );
    let remote_ctx = InvocationContext {
        workspace: WorkspaceId::new("ws:a").unwrap(),
        ..remote
    };
    assert!(matches!(
        service.read_bytes(&reference.id, &remote_ctx),
        Err(ArtifactError::Unauthorized { .. })
    ));
    service
        .grant_remote(
            &reference.id,
            capability::NodeId::new("peer-a").unwrap(),
            capability::unix_ms() + 60_000,
            &ctx,
        )
        .expect("grant");
    assert_eq!(
        service.read_bytes(&reference.id, &remote_ctx).unwrap(),
        bytes
    );

    let wrong_type = service.put_bytes(ArtifactUploadMeta::new("image/jpeg"), &bytes, &ctx);
    assert!(matches!(
        wrong_type,
        Err(ArtifactError::MimeMismatch { .. })
    ));

    service.revoke(&reference.id, &ctx).expect("revoke");
    assert!(matches!(
        service.read_bytes(&reference.id, &ctx),
        Err(ArtifactError::Revoked)
    ));

    let expiring = service
        .put_bytes(
            ArtifactUploadMeta::new("image/png").with_expiry(capability::unix_ms() + 10_000),
            &bytes,
            &ctx,
        )
        .expect("expiring");
    let removed = service.sweep_expired(capability::unix_ms() + 20_000);
    assert!(removed.iter().any(|item| item.id == expiring.id));
    assert!(matches!(
        service.read_bytes(&expiring.id, &ctx),
        Err(ArtifactError::NotFound(_))
    ));
}

#[test]
fn artifact_quotas_and_inline_limits_are_enforced() {
    let service = ArtifactService::with_quotas(ArtifactQuotas {
        max_bytes_per_artifact: 8,
        max_total_bytes: 16,
        max_artifacts: 1,
        max_pending_uploads: 1,
        max_inline_bytes: 16,
        allowed_media_types: None,
        default_retention_ms: None,
    });
    let ctx = local_ctx("inv:quota", "ws:a");
    let mut upload = service
        .begin_upload(ArtifactUploadMeta::new("image/png"), &ctx)
        .expect("begin");
    assert!(matches!(
        service.begin_upload(ArtifactUploadMeta::new("image/png"), &ctx),
        Err(ArtifactError::QuotaExceeded {
            resource: "max_pending_uploads"
        })
    ));
    assert!(matches!(
        upload.append(&[0u8; 16]),
        Err(ArtifactError::QuotaExceeded {
            resource: "max_bytes_per_artifact"
        })
    ));
    upload.append(b"\x89PNG\r\n\x1a").expect("append");
    let first = upload.finish().expect("finish");
    assert!(matches!(
        service.put_bytes(ArtifactUploadMeta::new("image/png"), &png_bytes(), &ctx),
        Err(ArtifactError::QuotaExceeded { .. })
    ));
    assert_eq!(service.usage().0, 1);
    assert!(first.size_bytes.is_some());

    let large_inline = CapabilityOutput {
        content: vec![CapabilityContent::File {
            name: "big.bin".to_string(),
            media_type: "application/octet-stream".to_string(),
            data: "x".repeat(64),
        }],
        structured: None,
        usage: None,
    };
    assert!(matches!(
        service.validate_output(&large_inline),
        Err(ArtifactError::QuotaExceeded {
            resource: "max_inline_bytes"
        })
    ));
    let artifact_output = CapabilityOutput::artifact(first.clone());
    service
        .validate_output(&artifact_output)
        .expect("artifact output is not inline");
}
