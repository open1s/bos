//! Bounded, ordered invocation events.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::artifact::ArtifactRef;
use crate::context::{InvocationId, TraceContext};
use crate::error::CapabilityError;
use crate::provider::CapabilityOutput;

/// Largest payload of one output chunk.
pub const MAX_OUTPUT_CHUNK_BYTES: usize = 64 * 1024;
/// Largest warning or progress message.
pub const MAX_EVENT_MESSAGE_BYTES: usize = 512;

/// Default bounded event capacity.
pub const DEFAULT_MAX_EVENTS: usize = 128;
/// Default bounded total bytes retained per invocation.
pub const DEFAULT_MAX_EVENT_BYTES: usize = 256 * 1024;
/// Default largest serialized event.
pub const DEFAULT_MAX_EVENT_SIZE: usize = 96 * 1024;

/// What one invocation reported.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InvocationEvent {
    /// The provider accepted the call.
    Started,
    /// Advisory progress.
    Progress {
        /// Fraction in 0..=1, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fraction: Option<f64>,
        /// Completed units, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        completed: Option<u64>,
        /// Total units, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total: Option<u64>,
        /// Unit name, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unit: Option<String>,
        /// Human-readable message.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// A bounded partial output chunk.
    OutputChunk {
        /// Provider-local chunk sequence.
        sequence: u64,
        /// Content type of the chunk.
        content_type: String,
        /// Bounded chunk bytes.
        data: Vec<u8>,
    },
    /// A host-authorized artifact became available.
    ArtifactAvailable {
        /// The artifact descriptor.
        artifact: ArtifactRef,
    },
    /// A non-fatal warning with a stable code.
    Warning {
        /// Stable warning code.
        code: String,
        /// Safe message.
        message: String,
    },
    /// The authoritative terminal result.
    Completed {
        /// The final output.
        output: CapabilityOutput,
    },
    /// The terminal provider failure.
    Failed {
        /// Stable error code.
        code: String,
        /// Safe message.
        message: String,
        /// Whether a retry may succeed.
        #[serde(default)]
        retryable: bool,
    },
    /// The terminal cancellation.
    Cancelled,
    /// The terminal deadline expiry.
    TimedOut,
}

impl InvocationEvent {
    /// Whether this event is a terminal outcome.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed { .. } | Self::Failed { .. } | Self::Cancelled | Self::TimedOut
        )
    }

    /// Whether this event is replaceable advisory progress.
    pub fn is_progress(&self) -> bool {
        matches!(self, Self::Progress { .. })
    }

    /// Validate shape and bounds.
    pub fn validate(&self) -> Result<(), EventError> {
        match self {
            Self::Progress {
                fraction,
                completed,
                total,
                unit,
                message,
            } => {
                if let Some(fraction) = fraction
                    && (!fraction.is_finite() || *fraction < 0.0 || *fraction > 1.0)
                {
                    return Err(EventError::Invalid {
                        message: "progress fraction must be finite and in 0..=1".to_string(),
                    });
                }
                if let (Some(completed), Some(total)) = (completed, total)
                    && completed > total
                {
                    return Err(EventError::Invalid {
                        message: "progress completed exceeds total".to_string(),
                    });
                }
                if unit.as_ref().is_some_and(|value| value.len() > 64) {
                    return Err(EventError::Invalid {
                        message: "progress unit is too long".to_string(),
                    });
                }
                if message
                    .as_ref()
                    .is_some_and(|value| value.len() > MAX_EVENT_MESSAGE_BYTES)
                {
                    return Err(EventError::Invalid {
                        message: "progress message is too long".to_string(),
                    });
                }
            }
            Self::OutputChunk {
                content_type, data, ..
            } => {
                if content_type.is_empty() || content_type.len() > 127 {
                    return Err(EventError::Invalid {
                        message: "output chunk content type must be 1..=127 bytes".to_string(),
                    });
                }
                if data.len() > MAX_OUTPUT_CHUNK_BYTES {
                    return Err(EventError::TooLarge {
                        bytes: data.len(),
                        limit: MAX_OUTPUT_CHUNK_BYTES,
                    });
                }
            }
            Self::Warning { code, message } => {
                validate_code(code)?;
                validate_message(message)?;
            }
            Self::Failed { code, message, .. } => {
                validate_code(code)?;
                validate_message(message)?;
            }
            Self::ArtifactAvailable { artifact } => {
                crate::artifact::validate_media_type(&artifact.media_type).map_err(|error| {
                    EventError::Invalid {
                        message: error.to_string(),
                    }
                })?;
            }
            Self::Started | Self::Completed { .. } | Self::Cancelled | Self::TimedOut => {}
        }
        Ok(())
    }
}

fn validate_code(code: &str) -> Result<(), EventError> {
    if code.is_empty()
        || code.len() > 64
        || !code.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_'
        })
    {
        return Err(EventError::Invalid {
            message: "event code must be 1..=64 lower-case identifier characters".to_string(),
        });
    }
    Ok(())
}

fn validate_message(message: &str) -> Result<(), EventError> {
    if message.len() > MAX_EVENT_MESSAGE_BYTES {
        return Err(EventError::Invalid {
            message: "event message is too long".to_string(),
        });
    }
    Ok(())
}

/// Map a capability failure to its terminal event.
pub fn terminal_event_for_error(error: &CapabilityError) -> InvocationEvent {
    match error {
        CapabilityError::Cancelled => InvocationEvent::Cancelled,
        CapabilityError::Timeout { .. } => InvocationEvent::TimedOut,
        other => InvocationEvent::Failed {
            code: error_code(other).to_string(),
            message: safe_message(&other.to_string()),
            retryable: matches!(
                other,
                CapabilityError::Unavailable { .. }
                    | CapabilityError::RateLimited { .. }
                    | CapabilityError::Transport { .. }
                    | CapabilityError::UnknownOutcome { .. }
            ),
        },
    }
}

/// Stable error code for one capability failure.
pub fn error_code(error: &CapabilityError) -> &'static str {
    match error {
        CapabilityError::Invalid { .. } => "invalid",
        CapabilityError::Denied { .. } => "denied",
        CapabilityError::NotFound { .. } => "not_found",
        CapabilityError::DelegationNotFound { .. } => "delegation_not_found",
        CapabilityError::Unavailable { .. } => "unavailable",
        CapabilityError::StaleDiscovery { .. } => "stale_discovery",
        CapabilityError::Duplicate { .. } => "duplicate",
        CapabilityError::RateLimited { .. } => "rate_limited",
        CapabilityError::Timeout { .. } => "timeout",
        CapabilityError::Cancelled => "cancelled",
        CapabilityError::ProviderFailed { .. } => "provider_failed",
        CapabilityError::Transport { .. } => "transport",
        CapabilityError::UnknownOutcome { .. } => "unknown_outcome",
        CapabilityError::ResourceLimit { .. } => "resource_limit",
        CapabilityError::JobNotReady { .. } => "job_not_ready",
    }
}

/// Truncate a failure message to the safe event bound.
pub fn safe_message(message: &str) -> String {
    message.chars().take(MAX_EVENT_MESSAGE_BYTES).collect()
}

/// One sequenced event record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventRecord {
    /// The invocation this event belongs to.
    pub invocation: InvocationId,
    /// Monotonically increasing host sequence, starting at 1.
    pub sequence: u64,
    /// Trace correlation.
    #[serde(default)]
    pub trace: TraceContext,
    /// The event body.
    pub event: InvocationEvent,
}

/// Limits applied to one invocation's event log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventLimits {
    /// Most retained event records.
    pub max_events: usize,
    /// Most retained serialized event bytes.
    pub max_bytes: usize,
    /// Largest single serialized event.
    pub max_event_bytes: usize,
}

impl Default for EventLimits {
    fn default() -> Self {
        Self {
            max_events: DEFAULT_MAX_EVENTS,
            max_bytes: DEFAULT_MAX_EVENT_BYTES,
            max_event_bytes: DEFAULT_MAX_EVENT_SIZE,
        }
    }
}

/// Why an event could not be accepted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EventError {
    /// The event contradicted the event contract.
    #[error("invalid invocation event: {message}")]
    Invalid {
        /// What was wrong.
        message: String,
    },
    /// One event exceeded the per-event limit.
    #[error("invocation event is {bytes} bytes; limit is {limit}")]
    TooLarge {
        /// Actual size.
        bytes: usize,
        /// Configured limit.
        limit: usize,
    },
    /// The bounded log is full and the event cannot be coalesced.
    #[error("invocation event log is full")]
    Backpressure,
    /// A terminal outcome was already recorded.
    #[error("a terminal outcome was already emitted")]
    TerminalAlreadyEmitted,
    /// The sink was closed.
    #[error("the invocation event sink is closed")]
    Closed,
}

struct SinkState {
    events: VecDeque<EventRecord>,
    bytes: usize,
    next_sequence: u64,
    terminal: bool,
    closed: bool,
    coalesced: u64,
    dropped: u64,
}

type EventObserver = Arc<dyn Fn(&EventRecord) + Send + Sync>;

struct SinkInner {
    invocation: InvocationId,
    trace: TraceContext,
    limits: EventLimits,
    state: Mutex<SinkState>,
    terminal_flag: AtomicBool,
    observer: Mutex<Option<EventObserver>>,
}

/// A bounded, ordered, non-blocking event log for one invocation.
#[derive(Clone)]
pub struct EventSink {
    inner: Arc<SinkInner>,
}

impl std::fmt::Debug for EventSink {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = lock_state(&self.inner);
        formatter
            .debug_struct("EventSink")
            .field("invocation", &self.inner.invocation)
            .field("events", &state.events.len())
            .field("bytes", &state.bytes)
            .field("terminal", &state.terminal)
            .finish()
    }
}

impl EventSink {
    /// Build a sink with default limits.
    pub fn new(invocation: InvocationId) -> Self {
        Self::with_limits(invocation, EventLimits::default(), TraceContext::default())
    }

    /// Build a sink with explicit limits and trace context.
    pub fn with_limits(invocation: InvocationId, limits: EventLimits, trace: TraceContext) -> Self {
        Self {
            inner: Arc::new(SinkInner {
                invocation,
                trace,
                limits,
                state: Mutex::new(SinkState {
                    events: VecDeque::new(),
                    bytes: 0,
                    next_sequence: 1,
                    terminal: false,
                    closed: false,
                    coalesced: 0,
                    dropped: 0,
                }),
                terminal_flag: AtomicBool::new(false),
                observer: Mutex::new(None),
            }),
        }
    }

    /// Install an observer invoked after each accepted event is retained.
    pub fn set_observer(&self, observer: impl Fn(&EventRecord) + Send + Sync + 'static) {
        *lock_observer(&self.inner) = Some(Arc::new(observer));
    }

    /// Remove any installed observer.
    pub fn clear_observer(&self) {
        *lock_observer(&self.inner) = None;
    }

    /// The invocation this sink belongs to.
    pub fn invocation(&self) -> &InvocationId {
        &self.inner.invocation
    }

    /// The effective limits.
    pub fn limits(&self) -> &EventLimits {
        &self.inner.limits
    }

    /// Record one event, returning its host sequence.
    pub fn emit(&self, event: InvocationEvent) -> Result<u64, EventError> {
        event.validate()?;
        let serialized = serde_json::to_vec(&event).map_err(|error| EventError::Invalid {
            message: error.to_string(),
        })?;
        let size = serialized.len();
        if size > self.inner.limits.max_event_bytes {
            return Err(EventError::TooLarge {
                bytes: size,
                limit: self.inner.limits.max_event_bytes,
            });
        }
        let mut state = lock_state(&self.inner);
        if state.closed {
            return Err(EventError::Closed);
        }
        if state.terminal {
            return Err(EventError::TerminalAlreadyEmitted);
        }
        let terminal = event.is_terminal();
        let progress = event.is_progress();
        let max_events = self.inner.limits.max_events.max(1);
        let max_bytes = self.inner.limits.max_bytes.max(1);

        if progress {
            if let Some(position) = state
                .events
                .iter()
                .rposition(|record| record.event.is_progress())
            {
                let old_size = serde_json::to_vec(&state.events[position].event)
                    .map(|bytes| bytes.len())
                    .unwrap_or(0);
                let new_bytes = state.bytes.saturating_sub(old_size).saturating_add(size);
                if new_bytes <= max_bytes {
                    let sequence = state.events[position].sequence;
                    state.events[position].event = event;
                    let record = state.events[position].clone();
                    state.bytes = new_bytes;
                    state.coalesced = state.coalesced.saturating_add(1);
                    drop(state);
                    if let Some(observer) = lock_observer(&self.inner).clone() {
                        observer(&record);
                    }
                    return Ok(sequence);
                }
                state.coalesced = state.coalesced.saturating_add(1);
                return Ok(state.next_sequence.saturating_sub(1));
            }
            if state.events.len() >= max_events || state.bytes.saturating_add(size) > max_bytes {
                state.coalesced = state.coalesced.saturating_add(1);
                return Ok(state.next_sequence.saturating_sub(1));
            }
        } else if state.events.len() >= max_events || state.bytes.saturating_add(size) > max_bytes {
            if terminal {
                while !state.events.is_empty()
                    && (state.events.len() >= max_events
                        || state.bytes.saturating_add(size) > max_bytes)
                {
                    if let Some(record) = state.events.pop_front() {
                        let record_size = serde_json::to_vec(&record.event)
                            .map(|bytes| bytes.len())
                            .unwrap_or(0);
                        state.bytes = state.bytes.saturating_sub(record_size);
                        state.dropped = state.dropped.saturating_add(1);
                    }
                }
            } else {
                while !state.events.is_empty()
                    && (state.events.len() >= max_events
                        || state.bytes.saturating_add(size) > max_bytes)
                {
                    let Some(position) = state
                        .events
                        .iter()
                        .position(|record| record.event.is_progress())
                    else {
                        break;
                    };
                    if let Some(record) = state.events.remove(position) {
                        let record_size = serde_json::to_vec(&record.event)
                            .map(|bytes| bytes.len())
                            .unwrap_or(0);
                        state.bytes = state.bytes.saturating_sub(record_size);
                        state.dropped = state.dropped.saturating_add(1);
                    }
                }
            }
            if state.events.len() >= max_events || state.bytes.saturating_add(size) > max_bytes {
                return Err(EventError::Backpressure);
            }
        }

        let sequence = state.next_sequence;
        state.next_sequence = sequence.saturating_add(1);
        state.bytes = state.bytes.saturating_add(size);
        let record = EventRecord {
            invocation: self.inner.invocation.clone(),
            sequence,
            trace: self.inner.trace.clone(),
            event,
        };
        state.events.push_back(record.clone());
        if terminal {
            state.terminal = true;
            self.inner.terminal_flag.store(true, Ordering::Release);
        }
        drop(state);
        if let Some(observer) = lock_observer(&self.inner).clone() {
            observer(&record);
        }
        Ok(sequence)
    }

    /// Emit `Started`.
    pub fn started(&self) -> Result<u64, EventError> {
        self.emit(InvocationEvent::Started)
    }

    /// Emit an advisory progress update.
    pub fn progress(
        &self,
        fraction: Option<f64>,
        completed: Option<u64>,
        total: Option<u64>,
        unit: Option<impl Into<String>>,
        message: Option<impl Into<String>>,
    ) -> Result<u64, EventError> {
        self.emit(InvocationEvent::Progress {
            fraction,
            completed,
            total,
            unit: unit.map(Into::into),
            message: message.map(Into::into),
        })
    }

    /// Emit a bounded output chunk.
    pub fn output_chunk(
        &self,
        sequence: u64,
        content_type: impl Into<String>,
        data: impl Into<Vec<u8>>,
    ) -> Result<u64, EventError> {
        self.emit(InvocationEvent::OutputChunk {
            sequence,
            content_type: content_type.into(),
            data: data.into(),
        })
    }

    /// Emit an available artifact.
    pub fn artifact_available(&self, artifact: ArtifactRef) -> Result<u64, EventError> {
        self.emit(InvocationEvent::ArtifactAvailable { artifact })
    }

    /// Emit a warning.
    pub fn warning(
        &self,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Result<u64, EventError> {
        self.emit(InvocationEvent::Warning {
            code: code.into(),
            message: message.into(),
        })
    }

    /// Emit the terminal completed event.
    pub fn completed(&self, output: CapabilityOutput) -> Result<u64, EventError> {
        self.emit(InvocationEvent::Completed { output })
    }

    /// Emit the terminal failure event.
    pub fn failed(
        &self,
        code: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
    ) -> Result<u64, EventError> {
        self.emit(InvocationEvent::Failed {
            code: code.into(),
            message: safe_message(&message.into()),
            retryable,
        })
    }

    /// Emit the terminal cancelled event.
    pub fn cancelled(&self) -> Result<u64, EventError> {
        self.emit(InvocationEvent::Cancelled)
    }

    /// Emit the terminal timed-out event.
    pub fn timed_out(&self) -> Result<u64, EventError> {
        self.emit(InvocationEvent::TimedOut)
    }

    /// Emit the terminal event for an error, if no terminal exists yet.
    pub fn fail_with(&self, error: &CapabilityError) -> Result<u64, EventError> {
        self.emit(terminal_event_for_error(error))
    }

    /// Whether a terminal outcome was recorded.
    pub fn has_terminal(&self) -> bool {
        self.inner.terminal_flag.load(Ordering::Acquire)
    }

    /// The terminal outcome, when recorded.
    pub fn terminal(&self) -> Option<InvocationEvent> {
        let state = lock_state(&self.inner);
        state
            .events
            .iter()
            .rev()
            .find(|record| record.event.is_terminal())
            .map(|record| record.event.clone())
    }

    /// Every retained event in order.
    pub fn all_events(&self) -> Vec<EventRecord> {
        lock_state(&self.inner).events.iter().cloned().collect()
    }

    /// Retained events with a sequence strictly greater than the cursor.
    pub fn events_since(&self, after: u64) -> Vec<EventRecord> {
        lock_state(&self.inner)
            .events
            .iter()
            .filter(|record| record.sequence > after)
            .cloned()
            .collect()
    }

    /// The earliest sequence still retained, or the next sequence when empty.
    pub fn earliest_sequence(&self) -> u64 {
        let state = lock_state(&self.inner);
        state
            .events
            .front()
            .map(|record| record.sequence)
            .unwrap_or(state.next_sequence)
    }

    /// The most recently assigned sequence, zero when none.
    pub fn last_sequence(&self) -> u64 {
        lock_state(&self.inner)
            .events
            .back()
            .map(|record| record.sequence)
            .unwrap_or(0)
    }

    /// Number of retained events.
    pub fn buffered_events(&self) -> usize {
        lock_state(&self.inner).events.len()
    }

    /// Retained serialized bytes.
    pub fn buffered_bytes(&self) -> usize {
        lock_state(&self.inner).bytes
    }

    /// Progress updates coalesced or dropped.
    pub fn coalesced(&self) -> u64 {
        lock_state(&self.inner).coalesced
    }

    /// Events dropped under bounded retention.
    pub fn dropped(&self) -> u64 {
        lock_state(&self.inner).dropped
    }

    /// Close the sink to further events.
    pub fn close(&self) {
        lock_state(&self.inner).closed = true;
    }
}

fn lock_state(inner: &SinkInner) -> MutexGuard<'_, SinkState> {
    inner
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn lock_observer(inner: &SinkInner) -> MutexGuard<'_, Option<EventObserver>> {
    inner
        .observer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
