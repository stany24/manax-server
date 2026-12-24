//! Access tokens are opaque random strings held in memory, with the caller's name and permissions snapshotted in
//! them.
//! Sessions (refresh tokens, stored hashed and rotated on use) are in the database and survive a restart.
//! The web UI's sessions are rows of the same table (`kind` [`WEB`]): their token is the cookie's, not rotated (a
//! browser sends requests in parallel), its idle expiry slid on use.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Duration, Utc};
use diesel::prelude::*;
use manax_library::dto::limits::ServerLimitsDto;
use manax_library::dto::permission::Permission;
use sha2::{Digest, Sha256};

use crate::schema::{sessions, user_permissions, users};
use crate::settings::Settings;

const ACCESS_TOKEN_LIFETIME: Duration = Duration::minutes(30);

/// The `kind` of a session opened by a client: a refresh token, rotated on use.
const CLIENT: i32 = 0;
/// The `kind` of a session opened by the web UI: a cookie token, never rotated.
const WEB: i32 = 1;
/// The idle expiry of a web session is written at most this often.
const SLIDE_EVERY: Duration = Duration::minutes(1);

#[derive(Debug, Clone)]
pub struct AccessToken {
    pub user_id: i64,
    pub session_id: i64,
    /// As at sign-in or the last refresh, for log lines.
    pub username: String,
    pub permissions: Arc<HashSet<Permission>>,
    pub expiry: DateTime<Utc>,
}

pub struct TokenPair {
    pub user_id: i64,
    pub access: String,
    pub refresh: String,
}

/// A web session just opened.
pub struct WebSignIn {
    /// For the cookie.
    pub token: String,
    /// How long the cookie is good for: the sessions' lifetime.
    pub lifetime: Duration,
}

/// The session a cookie belongs to.
#[derive(Debug, Clone, Copy)]
pub struct WebSession {
    pub id: i64,
    pub user_id: i64,
}

/// What presenting a refresh token came to.
pub enum Refreshed {
    Pair(TokenPair),
    /// Unknown or expired.
    Refused,
    /// Already traded for a new one: the session is ended. Its push connections are the caller's to close.
    Reused {
        user_id: i64,
        session_id: i64,
    },
}

#[derive(Queryable, Selectable)]
#[diesel(table_name = sessions, check_for_backend(diesel::sqlite::Sqlite))]
struct Session {
    id: i64,
    user_id: i64,
    token_hash: String,
    created: DateTime<Utc>,
    expiry: DateTime<Utc>,
}

pub struct TokenStore {
    access: RwLock<HashMap<String, AccessToken>>,
    /// For the lifetimes of the sessions.
    limits: Arc<Settings<ServerLimitsDto>>,
}

impl TokenStore {
    pub fn new(limits: Arc<Settings<ServerLimitsDto>>) -> Self {
        Self {
            access: RwLock::default(),
            limits,
        }
    }

    /// How long a session lasts without a refresh, and how long at most.
    fn lifetimes(&self) -> (Duration, Duration) {
        let limits = self.limits.current();
        (
            Duration::days(limits.refresh_idle_days.into()),
            Duration::days(limits.session_lifetime_days.into()),
        )
    }

    pub fn validate(&self, token: &str) -> Option<AccessToken> {
        let access = self.access.read().unwrap().get(token).cloned()?;
        (access.expiry > Utc::now()).then_some(access)
    }

    /// Opens a session for a user who just signed in.
    pub fn sign_in(&self, connection: &mut SqliteConnection, user_id: i64) -> QueryResult<TokenPair> {
        let refresh = random_token(64);
        let now = Utc::now();
        let session_id = diesel::insert_into(sessions::table)
            .values((
                sessions::user_id.eq(user_id),
                sessions::token_hash.eq(hash(&refresh)),
                sessions::created.eq(now),
                sessions::expiry.eq(now + self.lifetimes().0),
            ))
            .returning(sessions::id)
            .get_result(connection)?;
        let access = self.issue_access(connection, user_id, session_id)?;
        Ok(TokenPair {
            user_id,
            access,
            refresh,
        })
    }

    /// Trades a refresh token for a new pair. Each token is good for one refresh: the one it replaces is kept
    /// (`previous_token_hash`) only to tell a reuse, which ends the session, since one of its two holders stole it.
    pub fn refresh(&self, connection: &mut SqliteConnection, refresh: &str) -> QueryResult<Refreshed> {
        let presented = hash(refresh);
        let Some(session) = sessions::table
            .filter(sessions::kind.eq(CLIENT))
            .filter(
                sessions::token_hash
                    .eq(&presented)
                    .or(sessions::previous_token_hash.eq(&presented)),
            )
            .select(Session::as_select())
            .first(connection)
            .optional()?
        else {
            return Ok(Refreshed::Refused);
        };
        let now = Utc::now();
        let (idle, lifetime) = self.lifetimes();
        // The lifetime is read now too: a shortened one ends the sessions already older.
        if now > session.expiry.min(session.created + lifetime) {
            diesel::delete(sessions::table.find(session.id)).execute(connection)?;
            return Ok(Refreshed::Refused);
        }
        if session.token_hash != presented {
            return self.end_reused(connection, &session);
        }

        let rotated = random_token(64);
        let expiry = (now + idle).min(session.created + lifetime);
        let updated = diesel::update(
            sessions::table
                .find(session.id)
                .filter(sessions::token_hash.eq(&presented)),
        )
        .set((
            sessions::token_hash.eq(hash(&rotated)),
            sessions::previous_token_hash.eq(&presented),
            sessions::expiry.eq(expiry),
        ))
        .execute(connection)?;
        // Rotated by another refresh since it was read: the token was presented twice.
        if updated == 0 {
            return self.end_reused(connection, &session);
        }
        let access = self.issue_access(connection, session.user_id, session.id)?;
        Ok(Refreshed::Pair(TokenPair {
            user_id: session.user_id,
            access,
            refresh: rotated,
        }))
    }

    fn end_reused(&self, connection: &mut SqliteConnection, session: &Session) -> QueryResult<Refreshed> {
        self.sign_out(connection, session.id)?;
        Ok(Refreshed::Reused {
            user_id: session.user_id,
            session_id: session.id,
        })
    }

    /// Opens a web session for a user who just signed in. The token is random and stored hashed, as a refresh token
    /// is, but never traded for another.
    pub fn sign_in_web(&self, connection: &mut SqliteConnection, user_id: i64) -> QueryResult<WebSignIn> {
        let token = random_token(32);
        let now = Utc::now();
        let (idle, lifetime) = self.lifetimes();
        diesel::insert_into(sessions::table)
            .values((
                sessions::user_id.eq(user_id),
                sessions::token_hash.eq(hash(&token)),
                sessions::created.eq(now),
                sessions::expiry.eq((now + idle).min(now + lifetime)),
                sessions::kind.eq(WEB),
            ))
            .execute(connection)?;
        Ok(WebSignIn { token, lifetime })
    }

    /// The web session of a cookie's token, its idle expiry slid. `None` when unknown or expired (an expired one is
    /// deleted); the lifetime and idle time are read now, so a shortened one applies at once.
    pub fn web_session(&self, connection: &mut SqliteConnection, token: &str) -> QueryResult<Option<WebSession>> {
        let Some(session) = sessions::table
            .filter(sessions::kind.eq(WEB))
            .filter(sessions::token_hash.eq(hash(token)))
            .select(Session::as_select())
            .first(connection)
            .optional()?
        else {
            return Ok(None);
        };
        let now = Utc::now();
        let (idle, lifetime) = self.lifetimes();
        let last = session.created + lifetime;
        if now > session.expiry.min(last) {
            diesel::delete(sessions::table.find(session.id)).execute(connection)?;
            return Ok(None);
        }
        let expiry = (now + idle).min(last);
        if (expiry - session.expiry).abs() >= SLIDE_EVERY {
            diesel::update(sessions::table.find(session.id))
                .set(sessions::expiry.eq(expiry))
                .execute(connection)?;
        }
        Ok(Some(WebSession {
            id: session.id,
            user_id: session.user_id,
        }))
    }

    pub fn sign_out(&self, connection: &mut SqliteConnection, session_id: i64) -> QueryResult<()> {
        diesel::delete(sessions::table.find(session_id)).execute(connection)?;
        self.access
            .write()
            .unwrap()
            .retain(|_, token| token.session_id != session_id);
        Ok(())
    }

    /// Ends every session of the user and drops their access tokens.
    pub fn sign_out_user(&self, connection: &mut SqliteConnection, user_id: i64) -> QueryResult<()> {
        diesel::delete(sessions::table.filter(sessions::user_id.eq(user_id))).execute(connection)?;
        self.access.write().unwrap().retain(|_, token| token.user_id != user_id);
        Ok(())
    }

    /// Drops the access tokens of the user but keeps their sessions: their next refresh snapshots their permissions
    /// anew.
    pub fn revoke_access(&self, user_id: i64) {
        self.access.write().unwrap().retain(|_, token| token.user_id != user_id);
    }

    /// Drops the expired access tokens and sessions.
    pub fn sweep(&self, connection: &mut SqliteConnection) -> QueryResult<()> {
        let now = Utc::now();
        self.access.write().unwrap().retain(|_, token| token.expiry > now);
        diesel::delete(sessions::table.filter(sessions::expiry.lt(now))).execute(connection)?;
        Ok(())
    }

    fn issue_access(&self, connection: &mut SqliteConnection, user_id: i64, session_id: i64) -> QueryResult<String> {
        let codes: Vec<i32> = user_permissions::table
            .filter(user_permissions::user_id.eq(user_id))
            .select(user_permissions::permission)
            .load(connection)?;
        let permissions = codes.into_iter().filter_map(Permission::from_code).collect();
        let username = users::table.find(user_id).select(users::username).first(connection)?;
        let token = random_token(32);
        self.access.write().unwrap().insert(
            token.clone(),
            AccessToken {
                user_id,
                session_id,
                username,
                permissions: Arc::new(permissions),
                expiry: Utc::now() + ACCESS_TOKEN_LIFETIME,
            },
        );
        Ok(token)
    }
}

fn random_token(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    getrandom::fill(&mut buffer).expect("no random source");
    URL_SAFE_NO_PAD.encode(buffer)
}

fn hash(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_access_token_is_refused_once_expired() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = TokenStore::new(Arc::new(Settings::load(dir.path()).unwrap()));
        let add = |token: &str, expiry| {
            let access = AccessToken {
                user_id: 1,
                session_id: 1,
                username: "owner".to_owned(),
                permissions: Arc::default(),
                expiry,
            };
            store.access.write().unwrap().insert(token.to_owned(), access);
        };
        add("valid", Utc::now() + Duration::minutes(1));
        add("expired", Utc::now() - Duration::milliseconds(1));
        assert!(store.validate("valid").is_some());
        assert!(store.validate("expired").is_none());
    }
}
