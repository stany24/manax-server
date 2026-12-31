pub mod basic;
pub mod caller;
pub mod change_password;
pub mod grantor;
pub mod guess;
pub mod lockout;
pub mod password;
pub mod permissions;
pub mod sign_in;
pub mod tokens;
pub mod user;

pub use caller::Caller;

/// In characters. Every sign-in stores the name it was given: a longer one is no user's, and is refused unstored.
pub const MAX_USERNAME_LENGTH: usize = 50;

/// Whether no user can have this name, for its length.
pub fn is_username_too_long(username: &str) -> bool {
    username.chars().count() > MAX_USERNAME_LENGTH
}
