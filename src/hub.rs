//! The push channel's fan-out. Request handlers raise events with [`Hub::notify`] and
//! its siblings, which never wait and never fail. One background task works out who gets each event, in the order
//! they were raised: a client applies them as they arrive, so an update overtaken by the deletion that followed it
//! would bring the deleted item back. Permissions and age ratings are read from the database as the event goes out.
//!
//! Each connection has a bounded queue of frames written by its own task, so a client slow to read holds up only
//! itself. A full queue closes the connection: the client reconnects and resyncs on `Connected`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use axum::extract::ws::Utf8Bytes;
use diesel::Connection as _;
use diesel::prelude::*;
use manax_library::dto::permission::Permission;
use manax_library::dto::serie::SerieDto;
use manax_library::dto::user::UserRole;
use manax_library::notification::{Notification, NotificationType};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

use crate::db::{Connection, Database, DbError};
use crate::features::Features;
use crate::schema::{chapters, libraries, tags, user_permissions, users};
use crate::serie::{is_visible, load_persons, load_series, load_tag};
use crate::visibility::{ReadContext, Visibility, by_visibility, visible_libraries, visible_serie_ids, visible_tags};

/// Frames a connection may have waiting before it is closed.
const BACKLOG: usize = 256;
/// Connections a user may have open at once: a few devices, each with a connection or two while it reconnects.
pub const MAX_CONNECTIONS_PER_USER: usize = 8;

/// What a connection is for: a client of the API (Bearer) or a page of the web UI (cookie).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Client,
    Web,
}

/// Who gets an event.
#[derive(Debug)]
pub enum Audience {
    /// Every connection of the user.
    User(i64),
    /// The owner of the server.
    Owner,
    /// The users holding the permission.
    Permission(Permission),
    /// The users holding the permission, on every connection, and every other user on the connections of web pages:
    /// what a page needs to know to stay right (a feature turned on or off) though its user may not read it.
    PermissionAndWeb(Permission),
    /// The users holding the permission who may see the content, at its stored age rating when the event goes out.
    /// The others get `hidden`, if there is one, and so does everyone once the content is gone.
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
    /// Loaded per visibility as the event goes out. Readers an updated serie is now hidden from are told it is gone, as
    /// their client may still list it.
    Series {
        ids: Vec<i64>,
        updated: bool,
    },
    /// Loaded per visibility as the event goes out. Readers it is now hidden from are told it is gone.
    TagUpdated(i64),
    /// Loaded per visibility as the event goes out.
    PersonUpdated(i64),
}

struct Registered {
    user_id: i64,
    session_id: i64,
    kind: Kind,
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
    pub fn register(&self, user_id: i64, session_id: i64, kind: Kind) -> Option<(u64, mpsc::Receiver<Utf8Bytes>)> {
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
                kind,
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

    /// Closes the connections of web pages, whoever's: the web UI is turned off.
    pub fn disconnect_web(&self) {
        self.connections().retain(|_, connection| connection.kind != Kind::Web);
    }

    /// Closes every connection of the user.
    pub fn disconnect_user(&self, user_id: i64) {
        self.connections().retain(|_, connection| connection.user_id != user_id);
    }

    fn connections(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Registered>> {
        self.0.connections.lock().unwrap()
    }
}

/// The events of some users, in order. Nobody is in two of them for the same job.
struct Outgoing {
    users: HashSet<i64>,
    /// The connections that get them: all of the users' when `None`.
    only: Option<Kind>,
    notifications: Vec<Notification>,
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
        // Run apart so that a panic is logged and later events still go out.
        let loaded = tokio::spawn({
            let (db, features) = (db.clone(), features.clone());
            async move {
                // One transaction: every reader is told about the same state.
                db.run(move |connection| {
                    connection.transaction(|connection| resolve(connection, job, &users, &features))
                })
                .await
            }
        })
        .await;
        match loaded {
            Ok(Ok(outgoing)) => {
                for Outgoing {
                    users,
                    only,
                    notifications,
                } in outgoing
                {
                    for notification in notifications {
                        send(&inner, &users, only, &notification);
                    }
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
fn send(inner: &Inner, users: &HashSet<i64>, only: Option<Kind>, notification: &Notification) {
    if users.is_empty() {
        return;
    }
    let kind = notification.kind();
    let frame = match serde_json::to_string(notification) {
        Ok(json) => Utf8Bytes::from(json),
        Err(error) => {
            tracing::error!(%error, "Error sending message to clients: {kind:?}");
            return;
        }
    };
    let mut count = 0;
    inner.connections.lock().unwrap().retain(|id, connection| {
        if !users.contains(&connection.user_id) || only.is_some_and(|kind| kind != connection.kind) {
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
    if users.len() == 1 {
        let user = users.iter().next().unwrap();
        tracing::debug!("Message sent to user {user} ({count} connections): {kind:?}");
    } else {
        tracing::debug!("Message sent to {count} connections: {kind:?}");
    }
}

/// Works out what goes to which of the connected users.
fn resolve(
    connection: &mut Connection,
    job: Job,
    users: &[i64],
    features: &Features,
) -> Result<Vec<Outgoing>, DbError> {
    match job {
        Job::Send(send) => resolve_send(connection, *send, users, features),
        Job::Series { ids, updated } => {
            let ids: BTreeSet<i64> = ids.into_iter().collect();
            let wanted: Vec<i64> = ids.iter().copied().collect();
            per_visibility(
                connection,
                Permission::ReadSeries,
                users,
                features,
                |connection, visibility| {
                    let context = ReadContext::new(visibility, features);
                    let mut loaded: HashMap<i64, SerieDto> = load_series(connection, &context, &wanted)?
                        .into_iter()
                        .map(|serie| (serie.id, serie))
                        .collect();
                    Ok(ids
                        .iter()
                        .filter_map(|id| match loaded.remove(id) {
                            Some(serie) if updated => Some(Notification::SerieUpdated(Box::new(serie))),
                            Some(serie) => Some(Notification::SerieCreated(Box::new(serie))),
                            None => updated.then_some(Notification::SerieDeleted(*id)),
                        })
                        .collect())
                },
            )
        }
        Job::TagUpdated(id) => per_visibility(
            connection,
            Permission::ReadTags,
            users,
            features,
            |connection, visibility| {
                Ok(vec![match load_tag(connection, visibility, id)? {
                    Some(tag) => Notification::TagUpdated(tag),
                    None => Notification::TagDeleted(id),
                }])
            },
        ),
        // Persons are not rated: one who cannot be loaded is gone, and their deletion went out already.
        Job::PersonUpdated(id) => per_visibility(
            connection,
            Permission::ReadPersons,
            users,
            features,
            |connection, visibility| {
                Ok(load_persons(connection, visibility, Some(&[id]))?
                    .into_iter()
                    .map(Notification::PersonUpdated)
                    .collect())
            },
        ),
    }
}

/// What `events` gives for each visibility found among the users holding the permission, to those who have it. Content
/// is loaded as the routes load it, so that a reader is never pushed what they could not read.
fn per_visibility(
    connection: &mut Connection,
    permission: Permission,
    users: &[i64],
    features: &Features,
    events: impl Fn(&mut Connection, Visibility) -> QueryResult<Vec<Notification>>,
) -> Result<Vec<Outgoing>, DbError> {
    let readers = holding(connection, permission, users)?;
    let mut outgoing = Vec::new();
    for (visibility, users) in by_visibility(connection, features, &readers)? {
        outgoing.push(Outgoing {
            users,
            only: None,
            notifications: events(connection, visibility)?,
        });
    }
    Ok(outgoing)
}

fn resolve_send(
    connection: &mut Connection,
    (audience, notification): (Audience, Notification),
    users: &[i64],
    features: &Features,
) -> Result<Vec<Outgoing>, DbError> {
    let users: Vec<i64> = match audience {
        Audience::User(user) => users.iter().copied().filter(|connected| *connected == user).collect(),
        Audience::Owner => users::table
            .filter(users::id.eq_any(users))
            .filter(users::role.eq(UserRole::Owner as i32))
            .select(users::id)
            .load(connection)?,
        Audience::Permission(permission) => holding(connection, permission, users)?,
        Audience::PermissionAndWeb(permission) => {
            let holders = holding(connection, permission, users)?;
            let others = users.iter().copied().filter(|user| !holders.contains(user)).collect();
            return Ok(vec![
                Outgoing {
                    users: holders.into_iter().collect(),
                    only: None,
                    notifications: vec![notification.clone()],
                },
                Outgoing {
                    users: others,
                    only: Some(Kind::Web),
                    notifications: vec![notification],
                },
            ]);
        }
        Audience::Rated {
            permission,
            content,
            hidden,
        } => {
            return per_visibility(connection, permission, users, features, |connection, visibility| {
                // Nothing for content deleted since it was raised: clients add what they are told about but do not
                // know, so sending it would bring it back.
                Ok(if can_see(connection, visibility, content)? {
                    vec![notification.clone()]
                } else {
                    hidden.iter().cloned().collect()
                })
            });
        }
    };
    Ok(vec![Outgoing {
        users: users.into_iter().collect(),
        only: None,
        notifications: vec![notification],
    }])
}

/// The users among these holding the permission, checked once per user however many connections they have.
fn holding(connection: &mut Connection, permission: Permission, users: &[i64]) -> QueryResult<Vec<i64>> {
    user_permissions::table
        .filter(user_permissions::user_id.eq_any(users))
        .filter(user_permissions::permission.eq(permission as i32))
        .select(user_permissions::user_id)
        .load(connection)
}

/// Whether the content still exists and may be seen.
fn can_see(connection: &mut Connection, visibility: Visibility, content: Rated) -> QueryResult<bool> {
    let found: Option<i64> = match content {
        Rated::Serie(id) => return is_visible(connection, visibility, id),
        Rated::Library(id) => visible_libraries(visibility)
            .filter(libraries::id.eq(id))
            .select(libraries::id)
            .first(connection)
            .optional()?,
        Rated::Tag(id) => visible_tags(visibility)
            .filter(tags::id.eq(id))
            .select(tags::id)
            .first(connection)
            .optional()?,
        Rated::Chapter(id) => chapters::table
            .filter(chapters::id.eq(id))
            .filter(chapters::serie_id.eq_any(visible_serie_ids(visibility)))
            .select(chapters::id)
            .first(connection)
            .optional()?,
    };
    Ok(found.is_some())
}
