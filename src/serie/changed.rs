//! What follows a change of a serie, once it is stored: its automatic issues are checked again and the readers told.

use manax_library::dto::permission::Permission;
use manax_library::notification::Notification;

use crate::hub::Audience;
use crate::issues;
use crate::state::AppState;

/// What changed.
pub enum SerieChange {
    Created(i64),
    Updated {
        id: i64,
        /// The series whose similarity or relation to it changed with it: they list it, so they changed too.
        linked: Vec<i64>,
        /// The persons whose credits on it changed: their credits list the serie.
        persons: Vec<i64>,
    },
    /// Its chapters were added, replaced, renamed or removed.
    Chapters {
        id: i64,
        /// The number of the numbered chapter added or removed; none when its numbers stay the same.
        number: Option<i64>,
    },
    Deleted(i64),
}

/// The one step after a change of a serie, in this order: the issue checks and their events, then the serie and its
/// persons. An automatic age rating is brought up to date before, in the transaction of the change
/// ([`refresh_series`](super::refresh_series)).
pub async fn serie_changed(state: &AppState, change: SerieChange) {
    match change {
        SerieChange::Created(id) => {
            issues::serie_changed(state, id, None).await;
            state.hub.serie_created(id);
        }
        SerieChange::Updated { id, linked, persons } => {
            issues::serie_changed(state, id, None).await;
            state.hub.series_updated([id].into_iter().chain(linked).collect());
            for person in persons {
                state.hub.person_updated(person);
            }
        }
        SerieChange::Chapters { id, number } => {
            issues::serie_changed(state, id, number).await;
            state.hub.series_updated(vec![id]);
        }
        SerieChange::Deleted(id) => state.hub.notify(
            Audience::Permission(Permission::ReadSeries),
            Notification::SerieDeleted(id),
        ),
    }
}
