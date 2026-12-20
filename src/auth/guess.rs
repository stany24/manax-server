//! The one check of a password typed by someone, whichever way it comes in. Its steps can only be taken in order:
//! [`Guess::begin`] stores the attempt as a failure, or finds the caller locked out, before anything is checked;
//! [`Guess::verify`] checks the password, as slowly for a name nobody has; [`Right::settle`] turns the attempt into a
//! success. One dropped on the way stays a failure. Every refusal is logged and answered here.

use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::logging::LogName;

use super::lockout::{self, AttemptKind, Begun};
use super::password::{DUMMY_HASH, Turns};
use crate::error::{ApiError, ApiResult};
use crate::logging::sanitize;

/// The way a password comes in: how its attempt is stored, logged and refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    Login,
    /// HTTP Basic authentication, for the OPDS catalog.
    Catalog,
    PasswordChange,
}

impl Way {
    fn kind(self) -> AttemptKind {
        match self {
            Self::Login | Self::Catalog => AttemptKind::Login,
            Self::PasswordChange => AttemptKind::PasswordChange,
        }
    }
}

/// The user whose password is guessed.
pub struct Target {
    pub id: i64,
    pub password_hash: String,
}

/// A password about to be checked, its attempt stored as a failure unless the caller is locked out.
#[must_use]
pub struct Guess {
    way: Way,
    name: LogName,
    origin: LogName,
    begun: Begun,
    /// `None` for a name nobody has.
    stored: Option<String>,
}

impl Guess {
    /// `username` is the name given, `target` the user who has it, if any.
    pub fn begin(
        connection: &mut SqliteConnection,
        way: Way,
        username: &str,
        origin: &str,
        target: Option<Target>,
    ) -> QueryResult<Self> {
        let name = match &target {
            Some(target) => LogName::user(target.id, sanitize(username)),
            None => LogName::typed_user(sanitize(username)),
        };
        Ok(Self {
            way,
            name,
            origin: LogName::address(origin),
            begun: lockout::begin(connection, way.kind(), username, origin)?,
            stored: target.map(|target| target.password_hash),
        })
    }

    /// 429 `TooManyLoginAttempts` while locked out, without checking; 401 `BadCredentials` for a wrong password or a
    /// name nobody has, with a challenge for the catalog.
    pub async fn verify(self, passwords: &Turns, password: String) -> ApiResult<Right> {
        let Self { way, name, origin, .. } = self;
        let attempt = self.begun.map_err(|wait| {
            let seconds = wait.as_secs();
            match way {
                Way::Login => tracing::warn!("{name} from {origin} refused: locked out for {seconds}s"),
                Way::Catalog => tracing::warn!(
                    "Sign-in of {name} from {origin} to the OPDS catalog refused: locked out for {seconds}s"
                ),
                Way::PasswordChange => {
                    tracing::warn!("Password change of {name} from {origin} refused: locked out for {seconds}s");
                }
            }
            lockout::refusal(wait)
        })?;

        // Checked against a dummy hash for a user that does not exist, so the time taken does not tell.
        let known = self.stored.is_some();
        let stored = self.stored.unwrap_or_else(|| DUMMY_HASH.to_owned());
        let valid = passwords.verify(password, stored).await?;
        if known && valid {
            return Ok(Right { attempt });
        }
        let refusal = ApiError::unauthorized(ErrorCode::BadCredentials);
        Err(match way {
            Way::Login => {
                tracing::warn!("Failed login attempt for {name} from {origin}");
                refusal
            }
            Way::Catalog => {
                tracing::warn!("Failed sign-in of {name} from {origin} to the OPDS catalog");
                refusal.challenged()
            }
            Way::PasswordChange => {
                tracing::warn!("Wrong current password given by {name} from {origin}");
                refusal
            }
        })
    }
}

/// The password was right. Its attempt stays a failure until it is settled.
#[derive(Debug)]
#[must_use = "the attempt stays a failure until it is settled"]
pub struct Right {
    attempt: i64,
}

impl Right {
    pub fn settle(self, connection: &mut SqliteConnection) -> QueryResult<()> {
        lockout::succeed(connection, self.attempt)
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use axum::http::header::WWW_AUTHENTICATE;
    use axum::response::IntoResponse;

    use super::*;
    use crate::auth::password;
    use crate::db::{Database, DbError};
    use crate::schema::login_attempts;

    struct Guesses {
        db: Database,
        turns: Turns,
        hash: String,
        _folder: tempfile::TempDir,
    }

    impl Guesses {
        fn new() -> Self {
            let folder = tempfile::tempdir().unwrap();
            Self {
                db: Database::open(&folder.path().join("manax.db")).unwrap(),
                turns: Turns::default(),
                hash: password::hash("right"),
                _folder: folder,
            }
        }

        async fn begin(&self, way: Way, known: bool) -> Guess {
            let target = known.then(|| Target {
                id: 1,
                password_hash: self.hash.clone(),
            });
            self.db
                .run(move |c| Guess::begin(c, way, "ann", "10.0.0.1", target).map_err(DbError::from))
                .await
                .unwrap()
        }

        async fn outcomes(&self) -> Vec<(String, bool)> {
            self.db
                .run(|c| {
                    login_attempts::table
                        .order(login_attempts::id)
                        .select((login_attempts::kind, login_attempts::success))
                        .load(c)
                        .map_err(DbError::from)
                })
                .await
                .unwrap()
        }
    }

    fn status(refused: ApiResult<Right>) -> (StatusCode, bool) {
        let answer = refused.unwrap_err().into_response();
        (answer.status(), answer.headers().contains_key(WWW_AUTHENTICATE))
    }

    #[tokio::test]
    async fn an_attempt_is_a_failure_until_a_right_password_is_settled() {
        let guesses = Guesses::new();
        let guess = guesses.begin(Way::PasswordChange, true).await;
        let failed = [("PasswordChange".to_owned(), false)];
        assert_eq!(guesses.outcomes().await, failed, "before the check");
        let right = guess.verify(&guesses.turns, "right".into()).await.unwrap();
        assert_eq!(guesses.outcomes().await, failed, "before it is settled");
        guesses
            .db
            .run(|c| right.settle(c).map_err(DbError::from))
            .await
            .unwrap();
        assert_eq!(guesses.outcomes().await, [("PasswordChange".to_owned(), true)]);
    }

    #[tokio::test]
    async fn a_name_nobody_has_is_refused_as_a_wrong_password() {
        let guesses = Guesses::new();
        for known in [true, false] {
            let guess = guesses.begin(Way::Login, known).await;
            let refused = guess.verify(&guesses.turns, "wrong".into()).await;
            assert_eq!(status(refused), (StatusCode::UNAUTHORIZED, false));
        }
        assert_eq!(guesses.outcomes().await, vec![("Login".to_owned(), false); 2]);
    }

    #[tokio::test]
    async fn the_catalog_challenges_and_shares_the_lockout_of_the_login() {
        let guesses = Guesses::new();
        for _ in 0..6 {
            let guess = guesses.begin(Way::Catalog, true).await;
            let refused = guess.verify(&guesses.turns, "wrong".into()).await;
            assert_eq!(status(refused), (StatusCode::UNAUTHORIZED, true));
        }
        for way in [Way::Login, Way::Catalog, Way::PasswordChange] {
            let guess = guesses.begin(way, true).await;
            let refused = guess.verify(&guesses.turns, "right".into()).await;
            assert_eq!(status(refused).0, StatusCode::TOO_MANY_REQUESTS, "{way:?}");
        }
        assert_eq!(guesses.outcomes().await.len(), 6, "refused ones are not stored");
    }
}
