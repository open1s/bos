//! Generation identity and request-admission primitives.
//!
//! A generation is one activation of one extension version. It is deliberately
//! independent from the runtime process that executes it: multiple generations
//! may share one process, and retiring a generation must not imply shutting
//! that process down.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use uuid::Uuid;

use crate::types::ExtensionId;

/// Stable identity for one activation generation.
///
/// IDs are process-independent UUIDs so stale cleanup can never identify a
/// replacement generation merely because its extension ID is the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GenerationId(Uuid);

impl GenerationId {
    /// Allocate a new unique generation identity.
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    /// Return the UUID representation.
    #[must_use]
    pub const fn as_uuid(&self) -> &Uuid {
        &self.0
    }
}

impl Default for GenerationId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for GenerationId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, formatter)
    }
}

/// Whether a generation accepts new logical requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenerationAdmission {
    /// New requests may acquire a pin.
    Open,
    /// Normal retirement has closed admission; existing pins remain valid.
    Closed,
    /// Explicit revocation has closed admission.
    Revoked,
}

#[derive(Debug)]
struct GenerationState {
    admission: GenerationAdmission,
    active_requests: usize,
}

#[derive(Debug)]
struct GenerationInner {
    id: GenerationId,
    extension: ExtensionId,
    state: Mutex<GenerationState>,
}

/// One activation generation, independent of its runtime process.
///
/// Clones refer to the same admission state. Catalog implementations should
/// acquire request pins while holding their publication synchronization and
/// close admission under that same synchronization when retiring a published
/// generation.
#[derive(Clone)]
pub struct Generation {
    inner: Arc<GenerationInner>,
}

impl fmt::Debug for Generation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = lock_state(&self.inner);
        formatter
            .debug_struct("Generation")
            .field("id", &self.inner.id)
            .field("extension", &self.inner.extension)
            .field("admission", &state.admission)
            .field("active_requests", &state.active_requests)
            .finish()
    }
}

impl Generation {
    /// Create an open generation for one extension activation.
    ///
    /// This creates lifecycle identity only; it does not create or own a
    /// runtime process.
    #[must_use]
    pub fn new(extension: ExtensionId) -> Self {
        Self {
            inner: Arc::new(GenerationInner {
                id: GenerationId::new(),
                extension,
                state: Mutex::new(GenerationState {
                    admission: GenerationAdmission::Open,
                    active_requests: 0,
                }),
            }),
        }
    }

    /// The unique identity of this activation generation.
    #[must_use]
    pub fn id(&self) -> GenerationId {
        self.inner.id
    }

    /// The extension identifier that owns this generation.
    #[must_use]
    pub fn extension(&self) -> &ExtensionId {
        &self.inner.extension
    }

    /// Current request-admission state.
    #[must_use]
    pub fn admission(&self) -> GenerationAdmission {
        lock_state(&self.inner).admission
    }

    /// Number of logical request pins currently keeping this generation alive.
    #[must_use]
    pub fn active_requests(&self) -> usize {
        lock_state(&self.inner).active_requests
    }

    /// Whether all request pins have been released.
    #[must_use]
    pub fn is_drained(&self) -> bool {
        self.active_requests() == 0
    }

    /// Atomically acquire one logical request pin while admission is open.
    ///
    /// Cloning the returned lease shares the same logical pin; it does not
    /// increment the generation's request count again. The pin is released
    /// when the final lease clone is dropped.
    pub fn try_acquire_request(&self) -> Result<GenerationRequestLease, GenerationError> {
        let mut state = lock_state(&self.inner);
        if state.admission != GenerationAdmission::Open {
            return Err(GenerationError::AdmissionClosed {
                generation: self.inner.id,
                admission: state.admission,
            });
        }
        state.active_requests = state
            .active_requests
            .checked_add(1)
            .ok_or(GenerationError::RequestCountOverflow {
                generation: self.inner.id,
            })?;
        drop(state);

        Ok(GenerationRequestLease {
            inner: Arc::new(RequestLeaseInner {
                generation: Arc::clone(&self.inner),
            }),
        })
    }

    /// Close admission for normal retirement.
    ///
    /// Existing request pins remain valid and must be drained before the
    /// generation's contribution resources are destroyed.
    pub fn close_admission(&self) {
        let mut state = lock_state(&self.inner);
        if state.admission == GenerationAdmission::Open {
            state.admission = GenerationAdmission::Closed;
        }
    }

    /// Explicitly revoke the generation and reject all new request pins.
    ///
    /// This marks admission only. Cancelling already-running work is a
    /// separate host security operation and is intentionally not implied.
    pub fn revoke(&self) {
        lock_state(&self.inner).admission = GenerationAdmission::Revoked;
    }
}

fn lock_state(inner: &GenerationInner) -> MutexGuard<'_, GenerationState> {
    // The critical section contains only bounded state transitions and
    // counters. Recovering the inner value avoids turning one unrelated panic
    // into permanent inability to release request pins.
    inner
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug)]
struct RequestLeaseInner {
    generation: Arc<GenerationInner>,
}

impl Drop for RequestLeaseInner {
    fn drop(&mut self) {
        let mut state = lock_state(&self.generation);
        // A lease is created only after a successful increment. Saturating
        // subtraction makes Drop robust against an earlier poisoned lock
        // recovery without allowing a counter underflow.
        state.active_requests = state.active_requests.saturating_sub(1);
    }
}

/// RAII pin keeping one generation alive for a logical request.
///
/// Clones share one pin. A catalog snapshot may hold multiple distinct leases
/// for different generations; each lease is dropped independently.
#[derive(Debug, Clone)]
pub struct GenerationRequestLease {
    inner: Arc<RequestLeaseInner>,
}

impl GenerationRequestLease {
    /// The generation held by this request pin.
    #[must_use]
    pub fn generation_id(&self) -> GenerationId {
        self.inner.generation.id
    }

    /// The owning extension identifier.
    #[must_use]
    pub fn extension(&self) -> &ExtensionId {
        &self.inner.generation.extension
    }
}

/// Failure to acquire a request pin.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GenerationError {
    /// Normal retirement or explicit revocation has closed request admission.
    #[error("generation {generation} no longer accepts requests ({admission:?})")]
    AdmissionClosed {
        /// The generation that rejected admission.
        generation: GenerationId,
        /// Its current admission state.
        admission: GenerationAdmission,
    },
    /// The active request counter cannot represent another lease.
    #[error("generation {generation} request counter overflow")]
    RequestCountOverflow {
        /// The generation whose counter overflowed.
        generation: GenerationId,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generations_have_distinct_identity_even_for_the_same_extension() {
        let first = Generation::new(ExtensionId::parse("com.example.editor").expect("valid extension id"));
        let second = Generation::new(ExtensionId::parse("com.example.editor").expect("valid extension id"));

        assert_eq!(first.extension(), second.extension());
        assert_ne!(first.id(), second.id());
    }

    #[test]
    fn request_lease_is_released_after_its_last_clone() {
        let generation = Generation::new(ExtensionId::parse("com.example.editor").expect("valid extension id"));
        let lease = generation.try_acquire_request().expect("open generation");
        let clone = lease.clone();

        assert_eq!(generation.active_requests(), 1);
        assert_eq!(lease.generation_id(), generation.id());

        drop(lease);
        assert_eq!(generation.active_requests(), 1);
        drop(clone);

        assert_eq!(generation.active_requests(), 0);
        assert!(generation.is_drained());
    }

    #[test]
    fn closing_admission_rejects_new_requests_but_preserves_existing_pins() {
        let generation = Generation::new(ExtensionId::parse("com.example.editor").expect("valid extension id"));
        let lease = generation.try_acquire_request().expect("open generation");

        generation.close_admission();

        assert_eq!(generation.admission(), GenerationAdmission::Closed);
        assert_eq!(generation.active_requests(), 1);
        assert!(matches!(
            generation.try_acquire_request(),
            Err(GenerationError::AdmissionClosed {
                admission: GenerationAdmission::Closed,
                ..
            })
        ));

        drop(lease);
        assert!(generation.is_drained());
    }

    #[test]
    fn revocation_is_terminal_for_new_request_admission() {
        let generation = Generation::new(ExtensionId::parse("com.example.editor").expect("valid extension id"));
        generation.close_admission();
        generation.revoke();

        assert_eq!(generation.admission(), GenerationAdmission::Revoked);
        assert!(matches!(
            generation.try_acquire_request(),
            Err(GenerationError::AdmissionClosed {
                admission: GenerationAdmission::Revoked,
                ..
            })
        ));
    }

    #[test]
    fn racing_close_and_acquire_never_admits_after_close() {
        use std::sync::Barrier;
        use std::thread;

        let generation = Generation::new(ExtensionId::parse("com.example.editor").expect("valid extension id"));
        let barrier = Arc::new(Barrier::new(3));
        let acquire_generation = generation.clone();
        let acquire_barrier = Arc::clone(&barrier);
        let acquire = thread::spawn(move || {
            acquire_barrier.wait();
            acquire_generation.try_acquire_request()
        });

        let close_generation = generation.clone();
        let close_barrier = Arc::clone(&barrier);
        let close = thread::spawn(move || {
            close_barrier.wait();
            close_generation.close_admission();
        });

        barrier.wait();
        close.join().expect("close thread");
        let lease = acquire.join().expect("acquire thread");

        assert_eq!(generation.admission(), GenerationAdmission::Closed);
        match lease {
            Ok(lease) => {
                assert_eq!(generation.active_requests(), 1);
                drop(lease);
            }
            Err(GenerationError::AdmissionClosed {
                admission: GenerationAdmission::Closed,
                ..
            }) => assert_eq!(generation.active_requests(), 0),
            Err(other) => panic!("unexpected admission error: {other}"),
        }
        assert!(generation.is_drained());
    }

    #[test]
    fn generation_clones_share_admission_and_request_counts() {
        let generation = Generation::new(ExtensionId::parse("com.example.editor").expect("valid extension id"));
        let clone = generation.clone();
        let lease = clone.try_acquire_request().expect("open generation");

        assert_eq!(generation.active_requests(), 1);
        generation.close_admission();

        assert_eq!(clone.admission(), GenerationAdmission::Closed);
        drop(lease);
        assert!(clone.is_drained());
    }
}
