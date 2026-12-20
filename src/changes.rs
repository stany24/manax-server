//! Changes that run to their end, whoever still listens. A request is dropped when its client gives up or its time is
//! over, at any `.await` of its handler; what it stored by then stays stored. What follows a change (its events, the
//! access tokens it revokes, the files it removes) therefore never runs in the handler itself: [`AppState::change`]
//! runs it with the change, in a task the request only waits for. The server waits for these tasks before it stops.

use std::future::Future;

use tracing::Instrument;

use crate::db::Connection;
use crate::error::ApiResult;
use crate::state::AppState;

impl AppState {
    /// Runs the database work of a change then, once it is stored, what `follow` makes of it, and answers what `follow`
    /// returns. A change refused (an error of `work`) is followed by nothing. `follow` cannot fail the request: what it
    /// follows is already stored.
    pub async fn change<T, F>(
        &self,
        work: impl FnOnce(&mut Connection) -> ApiResult<T> + Send + 'static,
        follow: impl FnOnce(Self, T) -> F + Send + 'static,
    ) -> ApiResult<F::Output>
    where
        T: Send + 'static,
        F: Future<Output: Send + 'static> + Send + 'static,
    {
        let state = self.clone();
        self.to_the_end(async move {
            let stored = state.db.run(work).await?;
            Ok(follow(state, stored).await)
        })
        .await
    }

    /// For a change [`change`](Self::change) does not fit, such as one that writes files: runs all of `work` in a task
    /// the request waits for.
    pub async fn to_the_end<T: Send + 'static>(
        &self,
        work: impl Future<Output = ApiResult<T>> + Send + 'static,
    ) -> ApiResult<T> {
        self.changes
            .spawn(work.in_current_span())
            .await
            .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
    }
}
