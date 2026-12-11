//! Sign-in by HTTP Basic authentication, for the readers of the OPDS catalog (KOReader, Panels, Moon+...), which know
//! nothing of tokens. Only `/opds` is reachable this way: [`super::Caller`] asks for it there and nowhere else.
//!
//! The password is checked as a login is, lockout included, and recorded as a `Login`. The result is remembered for a
//! few minutes, as a reader sends the password with every request. The key is a digest of the user, the password and
//! the stored hash, with a secret of this process: changing the password ends it, and the cache holds no list of
//! password hashes. Passwords are checked one at a time: each costs far more memory than a request, so any number at
//! once would exhaust the server, and the lockout would be read by all of them before any failure was recorded.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::FromRequestParts;
use axum::http::StatusCode;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::Utc;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::dto::permission::Permission;
use manax_library::logging::LogName;
use sha2::{Digest, Sha256};

use super::lockout::{self, AttemptKind};
use super::password;
use super::tokens::AccessToken;
use crate::address::ClientAddress;
use crate::error::{ApiError, ApiResult};
use crate::logging::sanitize;
use crate::schema::{user_permissions, users};
use crate::state::AppState;

/// No user has a longer name (it is stored with every attempt), so a longer one is no password to look at.
const MAX_USERNAME_LENGTH: usize = 50;
const MAX_PASSWORD_LENGTH: usize = 1024;
const VERIFIED_LIFETIME: Duration = Duration::from_secs(5 * 60);

pub struct BasicSignIn {
    secret: [u8; 32],
    verified: Mutex<HashMap<String, Instant>>,
    /// Held while a password is checked.
    verifying: tokio::sync::Mutex<()>,
}

impl Default for BasicSignIn {
    fn default() -> Self {
        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret).expect("no random source");
        Self {
            secret,
            verified: Mutex::default(),
            verifying: tokio::sync::Mutex::new(()),
        }
    }
}

impl BasicSignIn {
    fn key(&self, user_id: i64, password: &str, stored: &str) -> String {
        let mut digest = Sha256::new();
        digest.update(self.secret);
        digest.update(user_id.to_be_bytes());
        for part in [password, stored] {
            digest.update([0]);
            digest.update(part.as_bytes());
        }
        digest.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn is_verified(&self, key: &str) -> bool {
        self.verified
            .lock()
            .unwrap()
            .get(key)
            .is_some_and(|expiry| *expiry > Instant::now())
    }

    fn remember(&self, key: String) {
        let now = Instant::now();
        let mut verified = self.verified.lock().unwrap();
        verified.retain(|_, expiry| *expiry > now);
        verified.insert(key, now + VERIFIED_LIFETIME);
    }
}

fn challenge() -> ApiError {
    ApiError::unauthorized(ErrorCode::BadCredentials).challenged()
}

/// The name and password of a Basic header. The password may contain colons, the name may not.
fn credentials(header: &str) -> Option<(String, String)> {
    let (scheme, encoded) = header.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = String::from_utf8(STANDARD.decode(encoded.trim()).ok()?).ok()?;
    let (username, password) = decoded.split_once(':')?;
    let valid = !username.is_empty() && username.len() <= MAX_USERNAME_LENGTH && password.len() <= MAX_PASSWORD_LENGTH;
    valid.then(|| (username.to_owned(), password.to_owned()))
}

struct Found {
    id: i64,
    username: String,
    password_hash: String,
}

/// Signs in the request by its Basic credentials. 401 with a challenge when there are none or they are wrong, 429 while
/// locked out.
pub async fn sign_in(state: &AppState, parts: &mut Parts) -> ApiResult<AccessToken> {
    let (username, password) = parts
        .headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(credentials)
        .ok_or_else(challenge)?;
    let ClientAddress(address) = ClientAddress::from_request_parts(parts, state).await?;
    let origin = address.to_string();

    // A server nobody claimed yet has no one to sign in: claiming it is left to the API.
    let name = username.clone();
    let found = state
        .db
        .run(move |connection| -> ApiResult<Option<Found>> {
            Ok(users::table
                .filter(users::username.eq(&name))
                .select((users::id, users::username, users::password_hash))
                .first::<(i64, String, String)>(connection)
                .optional()?
                .map(|(id, username, password_hash)| Found {
                    id,
                    username,
                    password_hash,
                }))
        })
        .await?;
    let key = found
        .as_ref()
        .map(|user| state.basic.key(user.id, &password, &user.password_hash));
    if !key.as_deref().is_some_and(|key| state.basic.is_verified(key)) {
        let _turn = state.basic.verifying.lock().await;
        // A request waiting its turn may have been signed in by the one before it.
        if !key.as_deref().is_some_and(|key| state.basic.is_verified(key)) {
            verify(state, found.as_ref(), key, username.clone(), password, origin).await?;
        }
    }
    let user = found.ok_or_else(challenge)?;

    let id = user.id;
    let permissions = state
        .db
        .run(move |connection| {
            user_permissions::table
                .filter(user_permissions::user_id.eq(id))
                .select(user_permissions::permission)
                .load::<i32>(connection)
                .map_err(ApiError::from)
        })
        .await?
        .into_iter()
        .filter_map(Permission::from_code)
        .collect();
    Ok(AccessToken {
        user_id: user.id,
        session_id: 0,
        username: user.username,
        permissions: std::sync::Arc::new(permissions),
        expiry: Utc::now() + chrono::Duration::from_std(VERIFIED_LIFETIME).unwrap_or_default(),
    })
}

/// Checks the password, as a login does: the lockout first, the attempt stored, a failure refused with a challenge.
async fn verify(
    state: &AppState,
    user: Option<&Found>,
    key: Option<String>,
    username: String,
    password: String,
    origin: String,
) -> ApiResult<()> {
    let (name, address) = (username.clone(), origin.clone());
    let locked = state
        .db
        .run(move |connection| lockout::check(connection, &name, &address).map_err(ApiError::from))
        .await?;
    if let Some(wait) = locked {
        tracing::warn!(
            "Sign-in of {} from {} to the OPDS catalog refused: locked out for {}s",
            LogName::typed_user(sanitize(&username)),
            LogName::address(&origin),
            wait.as_secs()
        );
        return Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, ErrorCode::TooManyLoginAttempts).retry_after(wait));
    }

    // Checked against a dummy hash for a user that does not exist, so the time taken does not tell.
    let stored = user
        .map_or(password::DUMMY_HASH, |user| user.password_hash.as_str())
        .to_owned();
    let valid = tokio::task::spawn_blocking(move || password::verify(&password, &stored)).await?;
    let user_id = user.map(|user| (user.id, user.username.clone()));
    let success = user_id.is_some() && valid;
    let (name, address) = (username.clone(), origin.clone());
    state
        .db
        .run(move |connection| -> ApiResult<()> {
            lockout::record(connection, AttemptKind::Login, &name, &address, success)?;
            if let (true, Some((id, _))) = (success, &user_id) {
                diesel::update(users::table.find(id))
                    .set(users::last_login.eq(Utc::now()))
                    .execute(connection)?;
            }
            Ok(())
        })
        .await?;
    let (Some(key), true) = (key, success) else {
        let name = match user {
            Some(user) => LogName::user(user.id, sanitize(&user.username)),
            None => LogName::typed_user(sanitize(&username)),
        };
        tracing::warn!(
            "Failed sign-in of {name} from {} to the OPDS catalog",
            LogName::address(&origin)
        );
        return Err(challenge());
    };
    state.basic.remember(key);
    if let Some(user) = user {
        tracing::info!(
            "{} signed in from {} to the OPDS catalog",
            LogName::user(user.id, sanitize(&user.username)),
            LogName::address(&origin)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(text: &str) -> String {
        format!("Basic {}", STANDARD.encode(text))
    }

    #[test]
    fn credentials_split_at_the_first_colon() {
        assert_eq!(
            credentials(&header("ann:pa:ss")),
            Some(("ann".to_owned(), "pa:ss".to_owned()))
        );
        assert_eq!(credentials(&header("ann:")), Some(("ann".to_owned(), String::new())));
    }

    #[test]
    fn unusable_credentials_are_none() {
        assert_eq!(credentials(&header(":secret")), None);
        assert_eq!(credentials(&header("no colon")), None);
        assert_eq!(credentials(&header(&format!("{}:x", "a".repeat(51)))), None);
        assert_eq!(credentials(&header(&format!("a:{}", "x".repeat(1025)))), None);
        assert_eq!(credentials("Bearer abc"), None);
        assert_eq!(credentials("Basic !!!"), None);
    }

    #[test]
    fn the_scheme_ignores_case() {
        assert!(credentials(&format!("basic {}", STANDARD.encode("a:b"))).is_some());
    }

    #[test]
    fn verified_keys_depend_on_everything_given() {
        let basic = BasicSignIn::default();
        let key = basic.key(1, "pass", "hash");
        assert_ne!(key, basic.key(2, "pass", "hash"));
        assert_ne!(key, basic.key(1, "other", "hash"));
        assert_ne!(key, basic.key(1, "pass", "new hash"));
        assert!(!basic.is_verified(&key));
        basic.remember(key.clone());
        assert!(basic.is_verified(&key));
    }
}
