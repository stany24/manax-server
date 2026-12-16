//! A lock per id.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{Mutex as IdMutex, OwnedMutexGuard};

/// One lock for each id, made when first asked for. Not reentrant: a holder that asks again waits for itself.
#[derive(Clone, Default)]
pub struct IdLocks(Arc<Mutex<HashMap<i64, Arc<IdMutex<()>>>>>);

/// The lock of an id, held until dropped.
pub struct IdLock {
    locks: IdLocks,
    id: i64,
    guard: Option<OwnedMutexGuard<()>>,
}

impl IdLocks {
    /// None when the lock is still held by another once `timeout` elapsed.
    pub async fn try_acquire(&self, id: i64, timeout: Duration) -> Option<IdLock> {
        let mutex = self.reference(id);
        match tokio::time::timeout(timeout, mutex.clone().lock_owned()).await {
            Ok(guard) => Some(self.lock(id, guard)),
            Err(_) => {
                self.release(id, mutex);
                None
            }
        }
    }

    /// Waits as long as it takes.
    pub async fn acquire(&self, id: i64) -> IdLock {
        let guard = self.reference(id).lock_owned().await;
        self.lock(id, guard)
    }

    fn lock(&self, id: i64, guard: OwnedMutexGuard<()>) -> IdLock {
        IdLock {
            locks: self.clone(),
            id,
            guard: Some(guard),
        }
    }

    fn reference(&self, id: i64) -> Arc<IdMutex<()>> {
        self.entries().entry(id).or_default().clone()
    }

    /// An id is only kept while someone holds or waits for its lock, so the entries do not pile up. Waiters and
    /// holders each own a reference, taken under the map's lock: with only the map's and this one left, none remain.
    fn release(&self, id: i64, mutex: Arc<IdMutex<()>>) {
        let mut entries = self.entries();
        if Arc::strong_count(&mutex) == 2 && entries.get(&id).is_some_and(|entry| Arc::ptr_eq(entry, &mutex)) {
            entries.remove(&id);
        }
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<i64, Arc<IdMutex<()>>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries().len()
    }
}

impl IdLock {
    pub fn id(&self) -> i64 {
        self.id
    }
}

impl Drop for IdLock {
    fn drop(&mut self) {
        if let Some(guard) = self.guard.take() {
            let mutex = OwnedMutexGuard::mutex(&guard).clone();
            drop(guard);
            self.locks.release(self.id, mutex);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHORT: Duration = Duration::from_millis(50);

    #[tokio::test]
    async fn a_held_lock_times_out_and_is_free_once_dropped() {
        let locks = IdLocks::default();
        let held = locks.try_acquire(1, SHORT).await.unwrap();
        assert!(locks.try_acquire(1, SHORT).await.is_none());
        assert!(locks.try_acquire(2, SHORT).await.is_some(), "other ids are not held");
        drop(held);
        assert!(locks.try_acquire(1, SHORT).await.is_some());
    }

    #[tokio::test]
    async fn a_waiter_gets_the_lock_when_it_is_released() {
        let locks = IdLocks::default();
        let held = locks.try_acquire(1, SHORT).await.unwrap();
        let waiter = tokio::spawn({
            let locks = locks.clone();
            async move { locks.try_acquire(1, Duration::from_secs(5)).await.is_some() }
        });
        tokio::time::sleep(SHORT).await;
        drop(held);
        assert!(waiter.await.unwrap());
    }

    #[tokio::test]
    async fn entries_are_dropped_once_nobody_holds_or_waits() {
        let locks = IdLocks::default();
        let held = locks.try_acquire(1, SHORT).await.unwrap();
        assert!(locks.try_acquire(1, SHORT).await.is_none());
        assert_eq!(locks.len(), 1);
        drop(held);
        assert_eq!(locks.len(), 0);
    }
}
