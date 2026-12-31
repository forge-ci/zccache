//! Bounded async state access and explicit operation gates.
//!
//! State guards are private. The synchronous callback cannot await or return
//! a borrow of the protected data. Operations that must span awaits use a
//! separate gate carrying no data, with an explicit acquisition budget.

pub use super::sync_barrier::{Barrier, ReadPermit, WritePermit};
pub use super::sync_publication::{
    PublicationBarrier, PublicationCommitPermit, PublicationDrainPermit, PublicationReadPermit,
};

use super::sync_watchdog::{Ticket, WaitKind};
use std::sync::Arc;
use std::time::Duration;

/// Budget for a brief in-memory state access.
pub const STATE_TIMEOUT: Duration = Duration::from_secs(15);
/// Budget for a queue behind an in-flight compile or maintenance operation.
pub const OPERATION_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// A synchronization operation could not acquire its resource in time.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("synchronization acquisition exceeded {0:?}")]
pub struct LockTimeout(pub Duration);

/// Data shared by async tasks; no API exposes the mutex or its guard.
#[derive(Debug)]
pub struct State<T> {
    inner: tokio::sync::Mutex<T>,
}

impl<T: Default> Default for State<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> State<T> {
    /// Create protected state.
    pub const fn new(value: T) -> Self {
        Self {
            inner: tokio::sync::Mutex::const_new(value),
        }
    }

    /// Access state synchronously after a bounded async acquisition.
    ///
    /// The callback's return type is independent of its argument's lifetime.
    /// Returning a future borrowing the state is therefore also rejected.
    ///
    /// ```compile_fail
    /// # async fn invalid() {
    /// use zccache_core::sync::{State, STATE_TIMEOUT};
    /// let state = State::new(1);
    /// let borrowed = state.with_for(STATE_TIMEOUT, |value| value).await;
    /// println!("{borrowed}");
    /// # }
    /// ```
    ///
    /// ```compile_fail
    /// # async fn invalid() {
    /// use zccache_core::sync::{State, STATE_TIMEOUT};
    /// let state = State::new(1);
    /// state.with_for(STATE_TIMEOUT, |value| async move {
    ///     std::future::ready(()).await;
    ///     *value += 1;
    /// }).await.await;
    /// # }
    /// ```
    #[track_caller]
    pub fn try_with_for<R, F: FnOnce(&mut T) -> R>(
        &self,
        bound: Duration,
        operation: F,
    ) -> impl std::future::Future<Output = Result<R, LockTimeout>> + use<'_, R, T, F> {
        let site = std::panic::Location::caller();
        self.try_with_at(bound, operation, site)
    }

    async fn try_with_at<R>(
        &self,
        bound: Duration,
        operation: impl FnOnce(&mut T) -> R,
        site: &'static std::panic::Location<'static>,
    ) -> Result<R, LockTimeout> {
        let mut ticket = Ticket::waiting(self, WaitKind::State, site);
        let mut guard = tokio::time::timeout(bound, self.inner.lock())
            .await
            .map_err(|_| LockTimeout(bound))?;
        ticket.holding(STATE_TIMEOUT);
        let result = operation(&mut guard);
        drop(guard);
        drop(ticket);
        Ok(result)
    }

    /// Access essential state, warning if the wait exceeds `bound`.
    #[track_caller]
    pub fn with_for<R, F: FnOnce(&mut T) -> R>(
        &self,
        bound: Duration,
        operation: F,
    ) -> impl std::future::Future<Output = R> + use<'_, R, T, F> {
        let site = std::panic::Location::caller();
        async move {
            let mut ticket = Ticket::waiting(self, WaitKind::State, site);
            let mut guard = super::sync_barrier::acquire(self.inner.lock(), bound, site).await;
            ticket.holding(STATE_TIMEOUT);
            operation(&mut guard)
        }
    }

    /// Access from a blocking worker. Never call this on an async executor.
    #[track_caller]
    pub fn with_blocking_for<R>(&self, bound: Duration, operation: impl FnOnce(&mut T) -> R) -> R {
        let site = std::panic::Location::caller();
        let mut ticket = Ticket::waiting(self, WaitKind::StateBlocking, site);
        let mut guard = super::sync_barrier::blocking_for(self.inner.lock(), bound);
        ticket.holding(STATE_TIMEOUT);
        operation(&mut guard)
    }

    /// Access from a blocking worker, returning an error if acquisition expires.
    #[track_caller]
    pub fn try_with_blocking_for<R>(
        &self,
        bound: Duration,
        operation: impl FnOnce(&mut T) -> R,
    ) -> Result<R, LockTimeout> {
        let mut ticket = Ticket::waiting(
            self,
            WaitKind::StateBlocking,
            std::panic::Location::caller(),
        );
        let mut guard = super::sync_barrier::try_blocking_for(self.inner.lock(), bound)?;
        ticket.holding(STATE_TIMEOUT);
        Ok(operation(&mut guard))
    }
}

/// Serialize whole operations without exposing a protected-data guard.
#[derive(Debug)]
pub struct Gate {
    inner: Arc<tokio::sync::Semaphore>,
}

/// An operation permit retains the gate's identity in weak per-key pools.
/// Release capacity before dropping the last gate owner.
#[derive(Debug)]
pub struct GatePermit {
    _permit: tokio::sync::OwnedSemaphorePermit,
    _gate: Arc<Gate>,
}

impl Default for Gate {
    fn default() -> Self {
        Self::new()
    }
}

impl Gate {
    /// Create a gate admitting one operation at a time.
    pub fn new() -> Self {
        Self::with_capacity(1)
    }

    /// Create a bounded-admission gate retaining the caller's concurrency cap.
    ///
    /// # Panics
    ///
    /// Panics if `permits` exceeds Tokio's semaphore capacity limit.
    #[must_use]
    pub fn with_capacity(permits: usize) -> Self {
        Self {
            inner: Arc::new(tokio::sync::Semaphore::new(permits)),
        }
    }

    /// Report current free capacity without waiting for admission.
    #[must_use]
    pub fn available_permits(&self) -> usize {
        self.inner.available_permits()
    }

    /// Attempt admission immediately without joining the wait queue.
    pub fn try_acquire(self: &Arc<Self>) -> Result<GatePermit, tokio::sync::TryAcquireError> {
        Arc::clone(&self.inner)
            .try_acquire_owned()
            .map(|permit| GatePermit {
                _permit: permit,
                _gate: Arc::clone(self),
            })
    }

    /// Acquire one operation permit within a mandatory budget.
    pub async fn try_acquire_for(
        self: &Arc<Self>,
        bound: Duration,
    ) -> Result<GatePermit, LockTimeout> {
        match tokio::time::timeout(bound, Arc::clone(&self.inner).acquire_owned()).await {
            Ok(Ok(permit)) => Ok(GatePermit {
                _permit: permit,
                _gate: Arc::clone(self),
            }),
            _ => Err(LockTimeout(bound)),
        }
    }

    /// Acquire an essential operation permit, warning if the wait exceeds `bound`.
    #[track_caller]
    pub fn acquire_for(
        self: &Arc<Self>,
        bound: Duration,
    ) -> impl std::future::Future<Output = GatePermit> + use<'_> {
        let site = std::panic::Location::caller();
        async move {
            let future = Arc::clone(&self.inner).acquire_owned();
            GatePermit {
                _permit: match super::sync_barrier::acquire(future, bound, site).await {
                    Ok(permit) => permit,
                    Err(_closed) => semaphore_closed(site),
                },
                _gate: Arc::clone(self),
            }
        }
    }

    /// Acquire on a blocking worker, preserving FIFO admission and ownership.
    #[track_caller]
    pub fn blocking_acquire_for(self: &Arc<Self>, bound: Duration) -> GatePermit {
        let site = std::panic::Location::caller();
        let future = Arc::clone(&self.inner).acquire_owned();
        GatePermit {
            _permit: match super::sync_barrier::blocking_for_at(future, bound, site) {
                Ok(permit) => permit,
                Err(_closed) => semaphore_closed(site),
            },
            _gate: Arc::clone(self),
        }
    }

    /// Attempt FIFO admission on a blocking worker within the specified budget.
    pub fn try_blocking_acquire_for(
        self: &Arc<Self>,
        bound: Duration,
    ) -> Result<GatePermit, LockTimeout> {
        super::sync_barrier::try_blocking_for(Arc::clone(&self.inner).acquire_owned(), bound)?
            .map(|permit| GatePermit {
                _permit: permit,
                _gate: Arc::clone(self),
            })
            .map_err(|_| LockTimeout(bound))
    }
}

/// The gate owns its semaphore and never closes it, so a closed-semaphore
/// error means the process state is corrupt. End the service so its
/// supervisor restarts it, rather than continuing without admission control.
#[cold]
fn semaphore_closed(site: &std::panic::Location<'_>) -> ! {
    tracing::error!(%site, "zccache: private operation semaphore closed; aborting");
    std::process::abort()
}

#[cfg(test)]
#[path = "sync_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "sync_watchdog_tests.rs"]
mod watchdog_tests;
