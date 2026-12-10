//! The per-serie folder lock.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{Mutex as FolderMutex, OwnedMutexGuard};

use crate::error::{ApiError, ApiResult};

/// How long a request waits for the folder of a serie before answering 503 `ServerBusy`, as in the C# server.
pub const SERIE_FOLDER_WAIT: Duration = Duration::from_secs(3);

/// Held while the folder of a serie is written to or moved, so that a move to another save point can neither miss a
/// file written meanwhile nor delete it. Not reentrant: a holder that asks again waits for itself.
#[derive(Clone, Default)]
pub struct SerieFolders(Arc<Mutex<HashMap<i64, Arc<FolderMutex<()>>>>>);

/// The folder of a serie, held until dropped.
pub struct SerieFolder {
    folders: SerieFolders,
    serie_id: i64,
    guard: Option<OwnedMutexGuard<()>>,
}

impl SerieFolders {
    /// None when the folder is still held by another once `timeout` elapsed.
    pub async fn try_acquire(&self, serie_id: i64, timeout: Duration) -> Option<SerieFolder> {
        let mutex = self.reference(serie_id);
        match tokio::time::timeout(timeout, mutex.clone().lock_owned()).await {
            Ok(guard) => Some(SerieFolder {
                folders: self.clone(),
                serie_id,
                guard: Some(guard),
            }),
            Err(_) => {
                self.release(serie_id, mutex);
                None
            }
        }
    }

    /// The folder for a background task: waits as long as it takes.
    pub async fn acquire(&self, serie_id: i64) -> SerieFolder {
        let guard = self.reference(serie_id).lock_owned().await;
        SerieFolder {
            folders: self.clone(),
            serie_id,
            guard: Some(guard),
        }
    }

    /// The folder for a request: waits [`SERIE_FOLDER_WAIT`], then answers 503 `ServerBusy`.
    pub async fn hold(&self, serie_id: i64) -> ApiResult<SerieFolder> {
        self.try_acquire(serie_id, SERIE_FOLDER_WAIT)
            .await
            .ok_or_else(ApiError::busy)
    }

    fn reference(&self, serie_id: i64) -> Arc<FolderMutex<()>> {
        self.entries().entry(serie_id).or_default().clone()
    }

    /// A serie is only kept while someone holds or waits for its folder, so the entries do not pile up. Waiters and
    /// holders each own a reference, taken under the map's lock: with only the map's and this one left, none remain.
    fn release(&self, serie_id: i64, mutex: Arc<FolderMutex<()>>) {
        let mut entries = self.entries();
        if Arc::strong_count(&mutex) == 2 && entries.get(&serie_id).is_some_and(|entry| Arc::ptr_eq(entry, &mutex)) {
            entries.remove(&serie_id);
        }
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<i64, Arc<FolderMutex<()>>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries().len()
    }
}

impl Drop for SerieFolder {
    fn drop(&mut self) {
        if let Some(guard) = self.guard.take() {
            let mutex = OwnedMutexGuard::mutex(&guard).clone();
            drop(guard);
            self.folders.release(self.serie_id, mutex);
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use manax_library::ErrorCode;

    use super::*;

    const SHORT: Duration = Duration::from_millis(50);

    #[tokio::test]
    async fn a_held_folder_times_out_and_is_free_once_dropped() {
        let folders = SerieFolders::default();
        let held = folders.try_acquire(1, SHORT).await.unwrap();
        assert!(folders.try_acquire(1, SHORT).await.is_none());
        assert!(
            folders.try_acquire(2, SHORT).await.is_some(),
            "other series are not held"
        );
        drop(held);
        assert!(folders.try_acquire(1, SHORT).await.is_some());
    }

    #[tokio::test]
    async fn a_waiter_gets_the_folder_when_it_is_released() {
        let folders = SerieFolders::default();
        let held = folders.try_acquire(1, SHORT).await.unwrap();
        let waiter = tokio::spawn({
            let folders = folders.clone();
            async move { folders.try_acquire(1, Duration::from_secs(5)).await.is_some() }
        });
        tokio::time::sleep(SHORT).await;
        drop(held);
        assert!(waiter.await.unwrap());
    }

    #[tokio::test]
    async fn entries_are_dropped_once_nobody_holds_or_waits() {
        let folders = SerieFolders::default();
        let held = folders.try_acquire(1, SHORT).await.unwrap();
        assert!(folders.try_acquire(1, SHORT).await.is_none());
        assert_eq!(folders.len(), 1);
        drop(held);
        assert_eq!(folders.len(), 0);
    }

    #[tokio::test]
    async fn a_request_waiting_too_long_answers_server_busy() {
        let folders = SerieFolders::default();
        let _held = folders.hold(1).await.unwrap();
        let error = folders.hold(1).await.err().unwrap();
        assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error.code, ErrorCode::ServerBusy);
    }
}
