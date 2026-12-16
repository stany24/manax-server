//! The push channel's fan-out. Request handlers raise events with [`Hub::notify`] and
//! its siblings, which never wait and never fail. One background task works out who gets each event, in the order
//! they were raised: a client applies them as they arrive, so an update overtaken by the deletion that followed it
//! would bring the deleted item back. Permissions and age ratings are read from the database as the event goes out.
//!
//! Each connection has a bounded queue of frames written by its own task, so a client slow to read holds up only
//! itself. A full queue closes the connection: the client reconnects and resyncs on `Connected`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use axum::extract::ws::Utf8Bytes;
use diesel::prelude::*;
use manax_library::dto::feature::FeatureType;
use manax_library::dto::permission::Permission;
use manax_library::dto::person::PersonDto;
use manax_library::dto::serie::SerieDto;
use manax_library::dto::tag::TagDto;
use manax_library::dto::user::UserRole;
use manax_library::notification::{Notification, NotificationType};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

use crate::db::{Connection, Database, DbError};
use crate::features::Features;
use crate::schema::{age_ratings, chapters, libraries, series, tags, user_permissions, users};
use crate::serie::{load_persons, load_series, load_tag};
use crate::visibility::{ReadContext, Visibility};

/// Frames a connection may have waiting before it is closed.
const BACKLOG: usize = 256;
/// Connections a user may have open at once: a few devices, each with a connection or two while it reconnects.
pub const MAX_CONNECTIONS_PER_USER: usize = 8;

/// Who gets an event.
#[derive(Debug)]
pub enum Audience {
    /// Every connection of the user.
    User(i64),
    /// The owner of the server.
    Owner,
    /// The users holding the permission.
    Permission(Permission),
    /// The users holding the permission who may see the content, at its stored age rating when the event goes out.
    /// The others get `hidden`, if there is one. Nothing goes out once the content is gone.
    Rated {
        permission: Permission,
        content: Rated,
        hidden: Option<Notification>,
    },
}

/// Age-rated content an event is about.
#[derive(Debug, Clone, Copy)]
pub enum Rated {
    Serie(i64),
    Library(i64),
    /// Rated as its serie.
    Chapter(i64),
    Tag(i64),
}

#[derive(Debug)]
enum Job {
    Send(Box<(Audience, Notification)>),
    /// Loaded as the event goes out, links cut per reader. Readers an updated serie is now hidden from are told it is
    /// gone, as their client may still list it.
    Series {
        ids: Vec<i64>,
        updated: bool,
    },
    /// Loaded as the event goes out, its series cut per reader. Readers it is now hidden from are told it is gone.
    TagUpdated(i64),
    /// Loaded as the event goes out, its credits cut per reader to the series they may see.
    PersonUpdated(i64),
}

struct Registered {
    user_id: i64,
    session_id: i64,
    frames: mpsc::Sender<Utf8Bytes>,
}

struct Inner {
    connections: Mutex<HashMap<u64, Registered>>,
    next_id: AtomicU64,
    jobs: mpsc::UnboundedSender<Job>,
}

#[derive(Clone)]
pub struct Hub(Arc<Inner>);

impl Hub {
    /// Starts the background task, which ends with the last clone of the hub. Needs a Tokio runtime.
    pub fn new(db: Database, features: Arc<Features>) -> Self {
        let (jobs, receiver) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner {
            connections: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            jobs,
        });
        tokio::spawn(work(Arc::downgrade(&inner), receiver, db, features));
        Self(inner)
    }

    pub fn notify(&self, audience: Audience, notification: Notification) {
        self.enqueue(Job::Send(Box::new((audience, notification))));
    }

    pub fn serie_created(&self, id: i64) {
        self.enqueue(Job::Series {
            ids: vec![id],
            updated: false,
        });
    }

    pub fn series_updated(&self, ids: Vec<i64>) {
        if !ids.is_empty() {
            self.enqueue(Job::Series { ids, updated: true });
        }
    }

    pub fn tag_updated(&self, id: i64) {
        self.enqueue(Job::TagUpdated(id));
    }

    pub fn person_updated(&self, id: i64) {
        self.enqueue(Job::PersonUpdated(id));
    }

    fn enqueue(&self, job: Job) {
        // Only fails once the task is gone, which it is not while the hub lives.
        let _ = self.0.jobs.send(job);
    }

    /// Adds a connection: its id, and the frames to write to it. The queue ends once it is dropped.
    /// None when the user has [`MAX_CONNECTIONS_PER_USER`] open already.
    pub fn register(&self, user_id: i64, session_id: i64) -> Option<(u64, mpsc::Receiver<Utf8Bytes>)> {
        let mut connections = self.connections();
        let open = connections
            .values()
            .filter(|connection| connection.user_id == user_id)
            .count();
        if open >= MAX_CONNECTIONS_PER_USER {
            return None;
        }
        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        let (frames, receiver) = mpsc::channel(BACKLOG);
        connections.insert(
            id,
            Registered {
                user_id,
                session_id,
                frames,
            },
        );
        Some((id, receiver))
    }

    pub fn unregister(&self, id: u64) {
        self.connections().remove(&id);
    }

    /// Closes the connections opened with the session.
    pub fn disconnect_session(&self, session_id: i64) {
        self.connections()
            .retain(|_, connection| connection.session_id != session_id);
    }

    /// Closes every connection of the user.
    pub fn disconnect_user(&self, user_id: i64) {
        self.connections().retain(|_, connection| connection.user_id != user_id);
    }

    fn connections(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Registered>> {
        self.0.connections.lock().unwrap()
    }
}

/// An event and the users it goes to.
struct Outgoing {
    users: HashSet<i64>,
    notification: Notification,
}

async fn work(inner: Weak<Inner>, mut jobs: mpsc::UnboundedReceiver<Job>, db: Database, features: Arc<Features>) {
    while let Some(job) = jobs.recv().await {
        let Some(inner) = inner.upgrade() else { return };
        let kind = job_kind(&job);
        let users: Vec<i64> = {
            let connections = inner.connections.lock().unwrap();
            let users: HashSet<i64> = connections.values().map(|connection| connection.user_id).collect();
            users.into_iter().collect()
        };
        if users.is_empty() {
            continue;
        }
        let age_rating = features.is_enabled(FeatureType::AgeRating);
        // For the whole audience: each reader's cut is made from it.
        let context = ReadContext::new(Visibility::Everything, &features);
        // Run apart so that a panic is logged and later events still go out.
        let loaded = tokio::spawn({
            let db = db.clone();
            async move {
                db.run(move |connection| resolve(connection, job, &users, age_rating, context))
                    .await
            }
        })
        .await;
        match loaded {
            Ok(Ok(outgoing)) => {
                for outgoing in outgoing {
                    send(&inner, outgoing);
                }
            }
            Ok(Err(error)) => tracing::error!(%error, "Error sending message to clients: {kind:?}"),
            Err(error) => tracing::error!(%error, "Error sending message to clients: {kind:?}"),
        }
    }
}

fn job_kind(job: &Job) -> NotificationType {
    match job {
        Job::Send(send) => send.1.kind(),
        Job::Series { updated: true, .. } => NotificationType::SerieUpdated,
        Job::Series { updated: false, .. } => NotificationType::SerieCreated,
        Job::TagUpdated(_) => NotificationType::TagUpdated,
        Job::PersonUpdated(_) => NotificationType::PersonUpdated,
    }
}

/// Serialized once, handed to the connections of its users without waiting for them to be written.
fn send(inner: &Inner, outgoing: Outgoing) {
    if outgoing.users.is_empty() {
        return;
    }
    let kind = outgoing.notification.kind();
    let frame = match serde_json::to_string(&outgoing.notification) {
        Ok(json) => Utf8Bytes::from(json),
        Err(error) => {
            tracing::error!(%error, "Error sending message to clients: {kind:?}");
            return;
        }
    };
    let mut count = 0;
    inner.connections.lock().unwrap().retain(|id, connection| {
        if !outgoing.users.contains(&connection.user_id) {
            return true;
        }
        match connection.frames.try_send(frame.clone()) {
            Ok(()) => {
                count += 1;
                true
            }
            Err(TrySendError::Full(_)) => {
                tracing::warn!("Hub connection {id} closed: {BACKLOG} messages waiting");
                false
            }
            Err(TrySendError::Closed(_)) => false,
        }
    });
    if outgoing.users.len() == 1 {
        let user = outgoing.users.iter().next().unwrap();
        tracing::debug!("Message sent to user {user} ({count} connections): {kind:?}");
    } else {
        tracing::debug!("Message sent to {count} connections: {kind:?}");
    }
}

/// Works out what goes to which of the connected users.
/// `context`: what series are loaded with, before they are cut per reader.
fn resolve(
    connection: &mut Connection,
    job: Job,
    users: &[i64],
    age_rating: bool,
    context: ReadContext,
) -> Result<Vec<Outgoing>, DbError> {
    match job {
        Job::Send(send) => resolve_send(connection, *send, users, age_rating),
        Job::Series { ids, updated } => {
            let users = holding(connection, Permission::ReadSeries, users)?;
            if users.is_empty() {
                return Ok(Vec::new());
            }
            let audience = AgeRatingAudience::load(connection, age_rating, &users)?;
            let loaded = load_series(connection, &context, &ids)?;
            series_outgoing(connection, &audience, users, loaded, updated)
        }
        Job::TagUpdated(id) => {
            let users = holding(connection, Permission::ReadTags, users)?;
            if users.is_empty() {
                return Ok(Vec::new());
            }
            let Some(tag) = load_tag(connection, Visibility::Everything, id)? else {
                // Deleted since: its deletion went out already.
                return Ok(Vec::new());
            };
            let audience = AgeRatingAudience::load(connection, age_rating, &users)?;
            tag_outgoing(connection, &audience, users, tag)
        }
        Job::PersonUpdated(id) => {
            let users = holding(connection, Permission::ReadPersons, users)?;
            if users.is_empty() {
                return Ok(Vec::new());
            }
            let Some(person) = load_persons(connection, Visibility::Everything, Some(&[id]))?.pop() else {
                // Deleted since: its deletion went out already.
                return Ok(Vec::new());
            };
            let audience = AgeRatingAudience::load(connection, age_rating, &users)?;
            person_outgoing(connection, &audience, users, person)
        }
    }
}

/// The person to every reader, their credits cut to the series each may see.
fn person_outgoing(
    connection: &mut Connection,
    audience: &AgeRatingAudience,
    users: HashSet<i64>,
    person: PersonDto,
) -> Result<Vec<Outgoing>, DbError> {
    let series = RatedIds {
        ratings: rated_series(connection, audience, &person.serie_ids)?,
        audience,
    };
    let mut cuts: HashMap<Vec<i64>, (PersonDto, HashSet<i64>)> = HashMap::new();
    for user in users {
        let mut cut = person.clone();
        cut.serie_ids.retain(|id| series.can_see(user, *id));
        cut.series.retain(|credit| series.can_see(user, credit.serie_id));
        cuts.entry(cut.serie_ids.clone())
            .or_insert_with(|| (cut, HashSet::new()))
            .1
            .insert(user);
    }
    Ok(cuts
        .into_values()
        .map(|(cut, readers)| Outgoing {
            users: readers,
            notification: Notification::PersonUpdated(cut),
        })
        .collect())
}

/// The tag to the readers who may see it, its series cut per reader; the others are told it is gone.
fn tag_outgoing(
    connection: &mut Connection,
    audience: &AgeRatingAudience,
    users: HashSet<i64>,
    tag: TagDto,
) -> Result<Vec<Outgoing>, DbError> {
    let series = RatedIds {
        ratings: rated_series(connection, audience, &tag.serie_ids)?,
        audience,
    };
    let (allowed, refused): (HashSet<i64>, HashSet<i64>) = users
        .into_iter()
        .partition(|user| audience.can_see(*user, tag.age_rating_id));
    let mut outgoing = vec![Outgoing {
        users: refused,
        notification: Notification::TagDeleted(tag.id),
    }];
    let mut cuts: HashMap<Vec<i64>, (TagDto, HashSet<i64>)> = HashMap::new();
    for user in allowed {
        let mut cut = tag.clone();
        cut.serie_ids.retain(|id| series.can_see(user, *id));
        cuts.entry(cut.serie_ids.clone())
            .or_insert_with(|| (cut, HashSet::new()))
            .1
            .insert(user);
    }
    outgoing.extend(cuts.into_values().map(|(cut, readers)| Outgoing {
        users: readers,
        notification: Notification::TagUpdated(cut),
    }));
    Ok(outgoing)
}

/// The stored ratings of these series, `None` while everyone sees everything.
fn rated_series(
    connection: &mut Connection,
    audience: &AgeRatingAudience,
    ids: &[i64],
) -> QueryResult<Option<HashMap<i64, Option<i64>>>> {
    if audience.sees_everything() {
        return Ok(None);
    }
    Ok(Some(
        series::table
            .filter(series::id.eq_any(ids))
            .select((series::id, series::age_rating_id))
            .load(connection)?
            .into_iter()
            .collect(),
    ))
}

fn resolve_send(
    connection: &mut Connection,
    (audience, notification): (Audience, Notification),
    users: &[i64],
    age_rating: bool,
) -> Result<Vec<Outgoing>, DbError> {
    match (audience, notification) {
        (Audience::User(user), notification) => Ok(if users.contains(&user) {
            vec![Outgoing {
                users: HashSet::from([user]),
                notification,
            }]
        } else {
            Vec::new()
        }),
        (Audience::Owner, notification) => {
            let users = users::table
                .filter(users::id.eq_any(users))
                .filter(users::role.eq(UserRole::Owner as i32))
                .select(users::id)
                .load::<i64>(connection)?
                .into_iter()
                .collect();
            Ok(vec![Outgoing { users, notification }])
        }
        (Audience::Permission(permission), notification) => {
            let users = holding(connection, permission, users)?;
            Ok(vec![Outgoing { users, notification }])
        }
        (
            Audience::Rated {
                permission,
                content,
                hidden,
            },
            notification,
        ) => {
            let Some(rating) = stored_rating(connection, content)? else {
                // Deleted since it was raised: its deletion went out already, and clients add what they are told
                // about but do not know, so sending it would bring it back.
                return Ok(Vec::new());
            };
            let users = holding(connection, permission, users)?;
            let audience = AgeRatingAudience::load(connection, age_rating, &users)?;
            let (allowed, refused): (HashSet<i64>, HashSet<i64>) =
                users.into_iter().partition(|user| audience.can_see(*user, rating));
            let mut outgoing = Vec::new();
            if let Some(hidden) = hidden {
                outgoing.push(Outgoing {
                    users: refused,
                    notification: hidden,
                });
            }
            outgoing.push(Outgoing {
                users: allowed,
                notification,
            });
            Ok(outgoing)
        }
    }
}

/// The users among these holding the permission, checked once per user however many connections they have.
fn holding(connection: &mut Connection, permission: Permission, users: &[i64]) -> QueryResult<HashSet<i64>> {
    Ok(user_permissions::table
        .filter(user_permissions::user_id.eq_any(users))
        .filter(user_permissions::permission.eq(permission as i32))
        .select(user_permissions::user_id)
        .load::<i64>(connection)?
        .into_iter()
        .collect())
}

/// The stored age rating of the content (inner `None` when unrated), `None` when it no longer exists.
fn stored_rating(connection: &mut Connection, content: Rated) -> QueryResult<Option<Option<i64>>> {
    match content {
        Rated::Serie(id) => series::table
            .find(id)
            .select(series::age_rating_id)
            .first(connection)
            .optional(),
        Rated::Library(id) => libraries::table
            .find(id)
            .select(libraries::age_rating_id)
            .first(connection)
            .optional(),
        Rated::Tag(id) => tags::table
            .find(id)
            .select(tags::age_rating_id)
            .first(connection)
            .optional(),
        Rated::Chapter(id) => chapters::table
            .inner_join(series::table)
            .filter(chapters::id.eq(id))
            .select(series::age_rating_id)
            .first(connection)
            .optional(),
    }
}

/// What a set of users may see, looked up once for all of them.
struct AgeRatingAudience {
    /// The value of every age rating by id; `None` while the age rating is off, as everyone sees everything then.
    ratings: Option<HashMap<i64, i64>>,
    /// The value of each user's age rating.
    limits: HashMap<i64, i64>,
}

impl AgeRatingAudience {
    fn load(connection: &mut Connection, enabled: bool, users: &HashSet<i64>) -> QueryResult<Self> {
        if !enabled {
            return Ok(Self {
                ratings: None,
                limits: HashMap::new(),
            });
        }
        let ratings: HashMap<i64, i64> = age_ratings::table
            .select((age_ratings::id, age_ratings::value))
            .load::<(i64, i64)>(connection)?
            .into_iter()
            .collect();
        let limits = users::table
            .filter(users::id.eq_any(users))
            .select((users::id, users::age_rating_id))
            .load::<(i64, i64)>(connection)?
            .into_iter()
            // A rating deleted in the meantime lets through unrated content only, like no user at all.
            .filter_map(|(user, rating)| Some((user, *ratings.get(&rating)?)))
            .collect();
        Ok(Self {
            ratings: Some(ratings),
            limits,
        })
    }

    fn sees_everything(&self) -> bool {
        self.ratings.is_none()
    }

    /// The rule of [`crate::visibility`], applied in memory.
    fn can_see(&self, user: i64, rating: Option<i64>) -> bool {
        let (Some(ratings), Some(rating)) = (&self.ratings, rating) else {
            return true;
        };
        // A rating deleted in the meantime no longer restricts anything.
        let Some(value) = ratings.get(&rating) else {
            return true;
        };
        self.limits.get(&user).is_some_and(|limit| value <= limit)
    }
}

/// Ids of age-rated content with their stored rating, to tell which a reader may see.
struct RatedIds<'a> {
    /// `None` while everyone sees everything.
    ratings: Option<HashMap<i64, Option<i64>>>,
    audience: &'a AgeRatingAudience,
}

impl RatedIds<'_> {
    /// Whether the content still exists and the user may see it. Always, while everyone sees everything.
    fn can_see(&self, user: i64, id: i64) -> bool {
        match &self.ratings {
            None => true,
            Some(ratings) => ratings
                .get(&id)
                .is_some_and(|rating| self.audience.can_see(user, *rating)),
        }
    }
}

/// What a serie keeps for a reader: its related and similar serie ids, its tags and its library.
type CutKey = (Vec<i64>, Vec<i64>, Vec<i64>, Option<i64>);

/// Each serie to the readers who may see it, its links to other series, its tags and its library cut per reader.
/// Readers who get the same serie share one message.
fn series_outgoing(
    connection: &mut Connection,
    audience: &AgeRatingAudience,
    users: HashSet<i64>,
    loaded: Vec<SerieDto>,
    updated: bool,
) -> Result<Vec<Outgoing>, DbError> {
    let (links, libraries, tag_ratings) = if audience.sees_everything() {
        (None, None, None)
    } else {
        let mut linked: Vec<i64> = loaded
            .iter()
            .flat_map(|serie| {
                serie
                    .relations
                    .iter()
                    .map(|relation| relation.related_serie_id)
                    .chain(serie.similar_serie_ids.iter().copied())
            })
            .collect();
        linked.sort_unstable();
        linked.dedup();
        let links: HashMap<i64, Option<i64>> = series::table
            .filter(series::id.eq_any(&linked))
            .select((series::id, series::age_rating_id))
            .load(connection)?
            .into_iter()
            .collect();
        let library_ids: Vec<i64> = loaded.iter().filter_map(|serie| serie.library_id).collect();
        let found: HashMap<i64, Option<i64>> = libraries::table
            .filter(libraries::id.eq_any(&library_ids))
            .select((libraries::id, libraries::age_rating_id))
            .load(connection)?
            .into_iter()
            .collect();
        let tag_ids: Vec<i64> = loaded.iter().flat_map(|serie| serie.tag_ids.iter().copied()).collect();
        let tag_ratings: HashMap<i64, Option<i64>> = tags::table
            .filter(tags::id.eq_any(&tag_ids))
            .select((tags::id, tags::age_rating_id))
            .load(connection)?
            .into_iter()
            .collect();
        (Some(links), Some(found), Some(tag_ratings))
    };
    let links = RatedIds {
        ratings: links,
        audience,
    };
    let libraries = RatedIds {
        ratings: libraries,
        audience,
    };
    let tags = RatedIds {
        ratings: tag_ratings,
        audience,
    };

    let mut outgoing = Vec::new();
    for serie in loaded {
        let mut refused = HashSet::new();
        let mut cuts: HashMap<CutKey, (SerieDto, HashSet<i64>)> = HashMap::new();
        for &user in &users {
            if !audience.can_see(user, serie.age_rating_id) {
                refused.insert(user);
                continue;
            }
            let mut cut = serie.clone();
            cut.relations
                .retain(|relation| links.can_see(user, relation.related_serie_id));
            cut.similar_serie_ids.retain(|id| links.can_see(user, *id));
            cut.tag_ids.retain(|id| tags.can_see(user, *id));
            cut.library_id = cut.library_id.filter(|id| libraries.can_see(user, *id));
            let key = (
                cut.relations.iter().map(|relation| relation.related_serie_id).collect(),
                cut.similar_serie_ids.clone(),
                cut.tag_ids.clone(),
                cut.library_id,
            );
            cuts.entry(key).or_insert_with(|| (cut, HashSet::new())).1.insert(user);
        }
        if updated && !refused.is_empty() {
            outgoing.push(Outgoing {
                users: refused,
                notification: Notification::SerieDeleted(serie.id),
            });
        }
        for (cut, readers) in cuts.into_values() {
            outgoing.push(Outgoing {
                users: readers,
                notification: if updated {
                    Notification::SerieUpdated(Box::new(cut))
                } else {
                    Notification::SerieCreated(Box::new(cut))
                },
            });
        }
    }
    Ok(outgoing)
}

#[cfg(test)]
mod tests {
    use super::AgeRatingAudience;
    use std::collections::HashMap;

    fn audience() -> AgeRatingAudience {
        AgeRatingAudience {
            ratings: Some(HashMap::from([(1, 0), (2, 12), (3, 18)])),
            limits: HashMap::from([(10, 12)]),
        }
    }

    #[test]
    fn a_user_sees_up_to_their_rating() {
        let audience = audience();
        assert!(audience.can_see(10, None));
        assert!(audience.can_see(10, Some(1)));
        assert!(audience.can_see(10, Some(2)));
        assert!(!audience.can_see(10, Some(3)));
    }

    #[test]
    fn an_unknown_user_sees_unrated_content_only() {
        let audience = audience();
        assert!(audience.can_see(99, None));
        assert!(!audience.can_see(99, Some(1)));
    }

    #[test]
    fn a_deleted_rating_restricts_nothing() {
        assert!(audience().can_see(99, Some(42)));
    }

    #[test]
    fn everyone_sees_everything_while_off() {
        let audience = AgeRatingAudience {
            ratings: None,
            limits: HashMap::new(),
        };
        assert!(audience.can_see(99, Some(3)));
    }
}
