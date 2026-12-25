//! Unit-only publication/admission barriers: permits never expose user data.

use super::sync::LockTimeout;
use super::sync_watchdog::warn_acquisition;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Shared/exclusive operation exclusion, separate from protected state.
#[derive(Debug, Clone)]
pub struct Barrier {
    inner: Arc<tokio::sync::RwLock<()>>,
}
/// Shared operation permit; safe to carry through async work.
pub struct ReadPermit {
    _guard: tokio::sync::OwnedRwLockReadGuard<()>,
}
/// Exclusive operation permit; safe to carry through async work.
pub struct WritePermit {
    _guard: tokio::sync::OwnedRwLockWriteGuard<()>,
}

impl Default for Barrier {
    fn default() -> Self {
        Self::new()
    }
}
impl Barrier {
    /// Create an unlocked barrier.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(tokio::sync::RwLock::new(())),
        }
    }
    /// Acquire shared ownership, warning if the wait exceeds `bound`.
    #[track_caller]
    pub fn read_for(
        &self,
        bound: Duration,
    ) -> impl std::future::Future<Output = ReadPermit> + use<'_> {
        let site = std::panic::Location::caller();
        async move {
            ReadPermit {
                _guard: acquire(Arc::clone(&self.inner).read_owned(), bound, site).await,
            }
        }
    }
    /// Try exclusive ownership; timeout leaves the queue without a permit.
    pub async fn try_write_for(&self, bound: Duration) -> Result<WritePermit, LockTimeout> {
        tokio::time::timeout(bound, Arc::clone(&self.inner).write_owned())
            .await
            .map(|guard| WritePermit { _guard: guard })
            .map_err(|_| LockTimeout(bound))
    }
    /// Acquire exclusive ownership, warning if the wait exceeds `bound`.
    #[track_caller]
    pub fn write_for(
        &self,
        bound: Duration,
    ) -> impl std::future::Future<Output = WritePermit> + use<'_> {
        let site = std::panic::Location::caller();
        async move {
            WritePermit {
                _guard: acquire(Arc::clone(&self.inner).write_owned(), bound, site).await,
            }
        }
    }
    /// Try shared ownership without blocking.
    pub fn try_read_owned(&self) -> Result<ReadPermit, tokio::sync::TryLockError> {
        Arc::clone(&self.inner)
            .try_read_owned()
            .map(|guard| ReadPermit { _guard: guard })
    }
    /// Try exclusive ownership without blocking.
    pub fn try_write(&self) -> Result<WritePermit, tokio::sync::TryLockError> {
        Arc::clone(&self.inner)
            .try_write_owned()
            .map(|guard| WritePermit { _guard: guard })
    }
    /// Shared ownership for blocking workers, with a warning budget.
    #[track_caller]
    pub fn blocking_read_for(&self, bound: Duration) -> ReadPermit {
        ReadPermit {
            _guard: blocking_for(Arc::clone(&self.inner).read_owned(), bound),
        }
    }
    /// Exclusive ownership for blocking workers, retaining FIFO queue position.
    #[track_caller]
    pub fn blocking_write_for(&self, bound: Duration) -> WritePermit {
        WritePermit {
            _guard: blocking_for(Arc::clone(&self.inner).write_owned(), bound),
        }
    }
}

struct ThreadWake(std::thread::Thread);
impl std::task::Wake for ThreadWake {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Warn once and keep polling the same future to retain its FIFO position.
pub(super) async fn acquire<F: std::future::Future>(
    future: F,
    bound: Duration,
    site: &std::panic::Location<'_>,
) -> F::Output {
    let mut future = std::pin::pin!(future);
    match tokio::time::timeout(bound, future.as_mut()).await {
        Ok(value) => value,
        Err(_) => {
            warn_acquisition(site, bound);
            future.await
        }
    }
}

/// Poll one acquisition for its entire wait. Recreating try-lock attempts
/// loses Tokio's queue position and lets later readers starve a writer.
/// The semaphore acquisition future needs no runtime or timer; its waker
/// unparks this blocking worker, and park_timeout supplies the deadline.
#[track_caller]
pub(super) fn blocking_for<F: std::future::Future>(future: F, bound: Duration) -> F::Output {
    blocking_for_at(future, bound, std::panic::Location::caller())
}

/// Like [`blocking_for`], with an explicit call site for the warning.
pub(super) fn blocking_for_at<F: std::future::Future>(
    future: F,
    bound: Duration,
    site: &std::panic::Location<'_>,
) -> F::Output {
    match poll_blocking::<F, std::convert::Infallible>(future, bound, |bound| {
        warn_acquisition(site, bound);
        None
    }) {
        Ok(value) => value,
        Err(never) => match never {},
    }
}

pub(super) fn try_blocking_for<F: std::future::Future>(
    future: F,
    bound: Duration,
) -> Result<F::Output, LockTimeout> {
    poll_blocking(future, bound, |bound| Some(LockTimeout(bound)))
}

/// Poll `future` on this thread. When `bound` elapses, `on_timeout` either
/// returns an error to stop waiting, or `None` to keep waiting indefinitely.
fn poll_blocking<F: std::future::Future, E>(
    future: F,
    bound: Duration,
    mut on_timeout: impl FnMut(Duration) -> Option<E>,
) -> Result<F::Output, E> {
    let started = Instant::now();
    let waker = std::task::Waker::from(Arc::new(ThreadWake(std::thread::current())));
    let mut context = std::task::Context::from_waker(&waker);
    // Without `unconstrained`, a Tokio primitive polled inside an async task
    // whose cooperative budget is spent answers Pending even when it is free.
    // The budget refills only when the task yields, which this loop never does,
    // so the thread parked for good, with every lock it already held.
    let mut future = std::pin::pin!(tokio::task::unconstrained(future));
    let mut reported = false;
    loop {
        if let std::task::Poll::Ready(value) =
            std::future::Future::poll(future.as_mut(), &mut context)
        {
            return Ok(value);
        }
        if reported {
            std::thread::park();
            continue;
        }
        let remaining = bound.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            if let Some(error) = on_timeout(bound) {
                return Err(error);
            }
            reported = true;
        } else {
            std::thread::park_timeout(remaining);
        }
    }
}
