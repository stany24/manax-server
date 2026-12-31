//! Changing one's own password, the same whichever [`Session`] the user goes on with: the pair of tokens of a client,
//! or the cookie of the web UI.

use diesel::prelude::*;
use manax_library::ErrorCode;
use manax_library::logging::LogName;
use manax_library::password as rule;

use super::guess::{Guess, Way};
use super::sign_in::Session;
use super::user::User;
use crate::error::{ApiError, ApiResult};
use crate::logging::sanitize;
use crate::routes::limits;
use crate::schema::users;
use crate::state::AppState;

/// Needs the current password, and counts as a sign-in attempt for the lockout, so a stolen session cannot be used to
/// guess it. Every session of the user ends; the caller goes on with the new one. 401 `BadCredentials` for a wrong
/// current password, 429 `TooManyLoginAttempts` while locked out, 400 `InvalidPassword` for a new one that breaks the
/// rule. `origin` is the address of the client.
pub async fn change_password<S: Session>(
    state: &AppState,
    user_id: i64,
    current: String,
    new: String,
    origin: String,
) -> ApiResult<(S, User)> {
    let (user, guess) = state
        .db
        .run({
            let origin = origin.clone();
            move |connection| -> ApiResult<(User, Guess)> {
                let user = users::table
                    .find(user_id)
                    .select(User::as_select())
                    .first(connection)
                    .optional()?
                    .ok_or_else(|| ApiError::unauthorized(ErrorCode::TokenRequired))?;
                let target = Some(user.target());
                let guess = Guess::begin(connection, Way::PasswordChange, &user.username, &origin, target)?;
                Ok((user, guess))
            }
        })
        .await?;
    let right = guess.verify(&state.passwords, current).await?;
    state
        .db
        .run(move |connection| right.settle(connection).map_err(ApiError::from))
        .await?;
    if !rule::is_valid(&new, &limits::current_rules(state)) {
        return Err(ApiError::bad_request(ErrorCode::InvalidPassword));
    }
    let hash = state.passwords.hash(new).await?;

    let tokens = state.tokens.clone();
    state
        .change(
            move |connection| -> ApiResult<(S, User)> {
                let session = connection.immediate_transaction(|connection| -> ApiResult<S> {
                    user.still_current(connection)?;
                    diesel::update(users::table.find(user.id))
                        .set(users::password_hash.eq(&hash))
                        .execute(connection)?;
                    tokens.sign_out_user(connection, user.id)?;
                    Ok(S::open(&tokens, connection, user.id)?)
                })?;
                Ok((session, user))
            },
            async move |state, (session, user)| {
                state.hub.disconnect_user(user.id);
                tracing::info!(
                    "User {} changed their password from {}",
                    LogName::user(user.id, sanitize(&user.username)),
                    LogName::address(origin)
                );
                (session, user)
            },
        )
        .await
}
