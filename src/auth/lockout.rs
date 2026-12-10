//! Sign-in throttling, as on the C# server: after `FREE_ATTEMPTS` failures in a row, each further one doubles the
//! wait, up to an hour. Counted per username and address, and per address alone, over sign-ins and password changes.

use chrono::{DateTime, Utc};
use diesel::prelude::*;

use crate::schema::login_attempts;

const FREE_ATTEMPTS: u32 = 5;
const BASE_BACKOFF_SECONDS: f64 = 15.0;
const LOOKBACK: i64 = 20;
const MAX_LOCKOUT_SECONDS: f64 = 3600.0;

/// What an attempt was, stored as the C# server's `Type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptKind {
    Login,
    PasswordChange,
    Resume,
    Claim,
    Logout,
    LogoutEverywhere,
}

impl AttemptKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Login => "Login",
            Self::PasswordChange => "PasswordChange",
            Self::Resume => "Resume",
            Self::Claim => "Claim",
            Self::Logout => "Logout",
            Self::LogoutEverywhere => "LogoutEverywhere",
        }
    }
}

/// The attempts that guess a password, the only ones the lockout counts.
const GUESSES: [&str; 2] = [AttemptKind::Login.as_str(), AttemptKind::PasswordChange.as_str()];

pub fn check(
    connection: &mut SqliteConnection,
    username: &str,
    origin: &str,
) -> QueryResult<Option<std::time::Duration>> {
    let recent = login_attempts::table
        .filter(login_attempts::origin.eq(origin))
        .filter(login_attempts::kind.eq_any(GUESSES))
        .order(login_attempts::id.desc())
        .select((login_attempts::timestamp, login_attempts::success))
        .limit(LOOKBACK);
    let by_username = lockout(
        recent
            .clone()
            .filter(login_attempts::username.eq(username))
            .load(connection)?,
    );
    let by_origin = lockout(recent.load(connection)?);
    Ok(by_username.max(by_origin))
}

pub fn record(
    connection: &mut SqliteConnection,
    kind: AttemptKind,
    username: &str,
    origin: &str,
    success: bool,
) -> QueryResult<()> {
    diesel::insert_into(login_attempts::table)
        .values((
            login_attempts::kind.eq(kind.as_str()),
            login_attempts::username.eq(username),
            login_attempts::origin.eq(origin),
            login_attempts::timestamp.eq(Utc::now()),
            login_attempts::success.eq(success),
        ))
        .execute(connection)?;
    Ok(())
}

/// `recent` is newest first.
fn lockout(recent: Vec<(DateTime<Utc>, bool)>) -> Option<std::time::Duration> {
    let failures = recent.iter().take_while(|(_, success)| !success).count() as u32;
    if failures <= FREE_ATTEMPTS {
        return None;
    }
    let seconds = (BASE_BACKOFF_SECONDS * 2f64.powi((failures - FREE_ATTEMPTS) as i32)).min(MAX_LOCKOUT_SECONDS);
    let until = recent[0].0 + chrono::Duration::milliseconds((seconds * 1000.0) as i64);
    (until - Utc::now())
        .to_std()
        .ok()
        .filter(|remaining| !remaining.is_zero())
}
