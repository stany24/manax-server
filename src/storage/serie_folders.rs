//! The per-serie folder lock.

use std::time::Duration;

use super::id_locks::{IdLock, IdLocks};
use crate::error::{ApiError, ApiResult};

/// How long a request waits for the folder of a serie before answering 503 `ServerBusy`.
pub const SERIE_FOLDER_WAIT: Duration = Duration::from_secs(3);

/// Held while the folder of a serie is written to or moved, so that a move to another save point can neither miss a
/// file written meanwhile nor delete it. Not reentrant: a holder that asks again waits for itself.
#[derive(Clone, Default)]
pub struct SerieFolders(IdLocks);

/// The folder of a serie, held until dropped. [`SerieFolder::locate`] gives what writes in it.
pub struct SerieFolder(IdLock);

impl SerieFolders {
    /// None when the folder is still held by another once `timeout` elapsed.
    pub async fn try_acquire(&self, serie_id: i64, timeout: Duration) -> Option<SerieFolder> {
        self.0.try_acquire(serie_id, timeout).await.map(SerieFolder)
    }

    /// The folder for a background task: waits as long as it takes.
    pub async fn acquire(&self, serie_id: i64) -> SerieFolder {
        SerieFolder(self.0.acquire(serie_id).await)
    }

    /// The folder for a request: waits [`SERIE_FOLDER_WAIT`], then answers 503 `ServerBusy`.
    pub async fn hold(&self, serie_id: i64) -> ApiResult<SerieFolder> {
        self.try_acquire(serie_id, SERIE_FOLDER_WAIT)
            .await
            .ok_or_else(ApiError::busy)
    }
}

impl SerieFolder {
    pub fn serie_id(&self) -> i64 {
        self.0.id()
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use manax_library::ErrorCode;

    use super::*;

    #[tokio::test]
    async fn a_request_waiting_too_long_answers_server_busy() {
        let folders = SerieFolders::default();
        let _held = folders.hold(1).await.unwrap();
        let error = folders.hold(1).await.err().unwrap();
        assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error.code, ErrorCode::ServerBusy);
    }
}
