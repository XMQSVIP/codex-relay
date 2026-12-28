//! Preserve the process read/write lease while allowing pool selection to
//! observe releases without queuing a writer ahead of a live tool callback.
use std::sync::Arc;
use tokio::sync::{Notify, OwnedRwLockReadGuard, RwLock, RwLockWriteGuard, TryLockError};

#[derive(Clone, Default)]
pub(crate) struct ActivityLock {
    inner: Arc<RwLock<()>>,
    released: Arc<Notify>,
}

pub(crate) struct Lease<T = OwnedRwLockReadGuard<()>> {
    guard: Option<T>,
    released: Arc<Notify>,
}

impl<T> Drop for Lease<T> {
    fn drop(&mut self) {
        drop(self.guard.take());
        self.released.notify_waiters();
    }
}

impl ActivityLock {
    fn lease<T>(&self, guard: T) -> Lease<T> {
        Lease {
            guard: Some(guard),
            released: self.released.clone(),
        }
    }

    pub(crate) fn changed(&self) -> impl Future<Output = ()> + Send + 'static {
        self.released.clone().notified_owned()
    }

    pub(crate) fn notify_change(&self) {
        self.released.notify_waiters();
    }

    pub(crate) async fn read_owned(self) -> Lease {
        self.lease(self.inner.clone().read_owned().await)
    }

    pub(crate) fn try_read_owned(self) -> Result<Lease, TryLockError> {
        Ok(self.lease(self.inner.clone().try_read_owned()?))
    }

    #[cfg(test)]
    pub(crate) async fn read(&self) -> Lease {
        self.clone().read_owned().await
    }

    pub(crate) async fn write(&self) -> Lease<RwLockWriteGuard<'_, ()>> {
        self.lease(self.inner.write().await)
    }

    pub(crate) fn try_write(&self) -> Result<Lease<RwLockWriteGuard<'_, ()>>, TryLockError> {
        Ok(self.lease(self.inner.try_write()?))
    }
}
