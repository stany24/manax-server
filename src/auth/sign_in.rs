//! Signing in with a name and a password, the same whichever [`Session`] it opens: the pair of tokens of a client, or
//! the cookie of the web UI. Everything between the form and the session is here: the names no user can have, the
//! lockout and the password ([`Guess`]), a password replaced meanwhile, the date of the last sign-in and the log.
//! The callers are left with how they answer, and with what a server nobody claimed is to them.

use chrono::Utc;
use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::logging::LogName;

use super::guess::{Guess, Right, Way};
use super::tokens::{TokenPair, TokenStore, WebSignIn};
use super::user::User;
use super::{MAX_USERNAME_LENGTH, is_username_too_long};
use crate::error::{ApiError, ApiResult};
use crate::logging::sanitize;
use crate::schema::users;
use crate::state::AppState;

/// What a sign-in opens.
pub trait Session: Sized + Send + 'static {
    /// Ends the log lines, to tell where the user signed in.
    const PLACE: &'static str;

    fn open(tokens: &TokenStore, connection: &mut SqliteConnection, user_id: i64) -> QueryResult<Self>;
}

impl Session for TokenPair {
    const PLACE: &'static str = "";

    fn open(tokens: &TokenStore, connection: &mut SqliteConnection, user_id: i64) -> QueryResult<Self> {
        tokens.sign_in(connection, user_id)
    }
}

impl Session for WebSignIn {
    const PLACE: &'static str = " to the web UI";

    fn open(tokens: &TokenStore, connection: &mut SqliteConnection, user_id: i64) -> QueryResult<Self> {
        tokens.sign_in_web(connection, user_id)
    }
}

/// Whether the server has no user yet, so can be claimed.
pub fn is_unclaimed(connection: &mut SqliteConnection) -> QueryResult<bool> {
    Ok(users::table.count().get_result::<i64>(connection)? == 0)
}

/// Opens a session for the user of this name and password; `None` on a server with no user yet, where nothing is
/// checked nor stored. 401 `BadCredentials` for a wrong name or password, 429 `TooManyLoginAttempts` while locked out.
/// `origin` is the address of the client.
pub async fn sign_in<S: Session>(
    state: &AppState,
    username: &str,
    password: &str,
    origin: &str,
) -> ApiResult<Option<(S, User)>> {
    let begun = state
        .db
        .run({
            let (username, origin) = (username.to_owned(), origin.to_owned());
            move |connection| begin::<S>(connection, &username, &origin)
        })
        .await?;
    let Some((guess, user)) = begun else {
        return Ok(None);
    };
    let right = guess.verify(&state.passwords, password.to_owned()).await?;
    // Only the password of a user is right.
    let user = user.ok_or_else(|| ApiError::unauthorized(ErrorCode::BadCredentials))?;

    let (tokens, origin) = (state.tokens.clone(), origin.to_owned());
    state
        .db
        .run(move |connection| open(connection, &tokens, user, right, &origin))
        .await
        .map(Some)
}

fn begin<S: Session>(
    connection: &mut SqliteConnection,
    username: &str,
    origin: &str,
) -> ApiResult<Option<(Guess, Option<User>)>> {
    if is_unclaimed(connection)? {
        return Ok(None);
    }
    if is_username_too_long(username) {
        tracing::warn!(
            "Failed login attempt for a username over {MAX_USERNAME_LENGTH} characters from {}{}",
            LogName::address(origin),
            S::PLACE
        );
        return Err(ApiError::unauthorized(ErrorCode::BadCredentials));
    }
    let user = users::table
        .filter(users::username.eq(username))
        .select(User::as_select())
        .first(connection)
        .optional()?;
    let target = user.as_ref().map(User::target);
    let guess = Guess::begin(connection, Way::Login, username, origin, target)?;
    Ok(Some((guess, user)))
}

/// Opens the session of a user who gave the right password.
fn open<S: Session>(
    connection: &mut SqliteConnection,
    tokens: &TokenStore,
    mut user: User,
    right: Right,
    origin: &str,
) -> ApiResult<(S, User)> {
    let now = Utc::now();
    let session = connection.immediate_transaction(|connection| -> ApiResult<S> {
        user.still_current(connection)?;
        right.settle(connection)?;
        diesel::update(users::table.find(user.id))
            .set(users::last_login.eq(now))
            .execute(connection)?;
        Ok(S::open(tokens, connection, user.id)?)
    })?;
    user.last_login = Some(now);
    tracing::info!(
        "User {} logged in successfully from {}{}",
        LogName::user(user.id, sanitize(&user.username)),
        LogName::address(origin),
        S::PLACE
    );
    Ok((session, user))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::http::StatusCode;

    use super::*;
    use crate::auth::password::{self, Turns};
    use crate::db::Database;
    use crate::schema::{login_attempts, sessions};
    use crate::settings::Settings;

    const ORIGIN: &str = "10.0.0.1";

    struct Fixture {
        db: Database,
        tokens: Arc<TokenStore>,
        _folder: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let folder = tempfile::tempdir().unwrap();
            Self {
                db: Database::open(&folder.path().join("manax.db")).unwrap(),
                tokens: Arc::new(TokenStore::new(Arc::new(Settings::load(folder.path()).unwrap()))),
                _folder: folder,
            }
        }

        async fn run<T: Send + 'static>(
            &self,
            work: impl FnOnce(&mut SqliteConnection) -> ApiResult<T> + Send + 'static,
        ) -> ApiResult<T> {
            self.db.run(move |connection| work(connection)).await
        }

        async fn set_password(&self, password: &str) {
            let hash = password::hash(password);
            self.run(move |connection| {
                diesel::insert_into(users::table)
                    .values((
                        users::id.eq(1),
                        users::username.eq("ann"),
                        users::password_hash.eq(&hash),
                        users::role.eq(1),
                        users::creation.eq(Utc::now()),
                        users::age_rating_id.eq(1),
                    ))
                    .on_conflict(users::id)
                    .do_update()
                    .set(users::password_hash.eq(&hash))
                    .execute(connection)?;
                Ok(())
            })
            .await
            .unwrap();
        }

        /// The outcome of each attempt stored, the kind of each session open, and whether the user ever signed in.
        async fn stored(&self) -> (Vec<bool>, Vec<i32>, bool) {
            self.run(|connection| {
                Ok((
                    login_attempts::table.select(login_attempts::success).load(connection)?,
                    sessions::table.select(sessions::kind).load(connection)?,
                    users::table
                        .filter(users::last_login.is_not_null())
                        .count()
                        .get_result::<i64>(connection)?
                        == 1,
                ))
            })
            .await
            .unwrap()
        }
    }

    async fn opens_one_session<S: Session>(kind: i32) {
        let fixture = Fixture::new();
        let begun = fixture.run(|connection| begin::<S>(connection, "ann", ORIGIN)).await;
        assert!(begun.unwrap().is_none(), "nobody to sign in on a server with no user");
        assert_eq!(fixture.stored().await, (vec![], vec![], false));

        fixture.set_password("right").await;
        let begun = fixture.run(|connection| begin::<S>(connection, "ann", ORIGIN)).await;
        let (guess, user) = begun.unwrap().unwrap();
        let right = guess.verify(&Turns::default(), "right".to_owned()).await.unwrap();
        let tokens = fixture.tokens.clone();
        let opened = fixture
            .run(move |connection| open::<S>(connection, &tokens, user.unwrap(), right, ORIGIN))
            .await;
        assert!(opened.unwrap().1.last_login.is_some());
        assert_eq!(fixture.stored().await, (vec![true], vec![kind], true));
    }

    /// The password was right when it was checked, and is not any more when the session would open.
    async fn a_replaced_password_opens_nothing<S: Session>() {
        let fixture = Fixture::new();
        fixture.set_password("right").await;
        let begun = fixture.run(|connection| begin::<S>(connection, "ann", ORIGIN)).await;
        let (guess, user) = begun.unwrap().unwrap();
        let right = guess.verify(&Turns::default(), "right".to_owned()).await.unwrap();
        fixture.set_password("other").await;
        let tokens = fixture.tokens.clone();
        let refused = fixture
            .run(move |connection| open::<S>(connection, &tokens, user.unwrap(), right, ORIGIN))
            .await;
        assert_eq!(refused.err().unwrap().status, StatusCode::UNAUTHORIZED);
        assert_eq!(fixture.stored().await, (vec![false], vec![], false));
    }

    #[tokio::test]
    async fn a_sign_in_opens_the_session_asked_for() {
        opens_one_session::<TokenPair>(0).await;
        opens_one_session::<WebSignIn>(1).await;
    }

    #[tokio::test]
    async fn a_password_replaced_while_it_was_checked_opens_no_session() {
        a_replaced_password_opens_nothing::<TokenPair>().await;
        a_replaced_password_opens_nothing::<WebSignIn>().await;
    }
}
