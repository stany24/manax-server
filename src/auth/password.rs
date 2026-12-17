//! Argon2id, stored as `base64(salt):base64(hash)`.

use std::sync::Arc;

use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio::sync::Semaphore;

/// Argon2 runs at most `PARALLEL_CHECKS` at a time on the whole server: each run costs `MEMORY_KIB` of memory, so any
/// number at once could exhaust it. The lockout does not rely on it: guesses store their failure before their check
/// ([`super::lockout::begin`]).
///
/// A permit is moved into the blocking work that hashes: a request dropped meanwhile does not free it early.
#[derive(Clone)]
pub struct Turns(Arc<Semaphore>);

const PARALLEL_CHECKS: usize = 5;

impl Default for Turns {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(PARALLEL_CHECKS)))
    }
}

impl Turns {
    /// Hashes a new password once a permit is free, first come first served.
    pub async fn hash(&self, password: String) -> Result<String, tokio::task::JoinError> {
        self.run(move || hash(&password)).await
    }

    /// Checks a password against its stored hash once a permit is free.
    pub async fn verify(&self, password: String, stored: String) -> Result<bool, tokio::task::JoinError> {
        self.run(move || verify(&password, &stored)).await
    }

    async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, tokio::task::JoinError> {
        let permit = self
            .0
            .clone()
            .acquire_owned()
            .await
            .expect("the semaphore is never closed");
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        })
        .await
    }
}

const MEMORY_KIB: u32 = 30_000;
const ITERATIONS: u32 = 4;
const PARALLELISM: u32 = 2;
const SALT_SIZE: usize = 16;
const HASH_SIZE: usize = 32;

const SPECIAL_CHARACTERS: &str = r#"!@#$%^&*()_+-=[]{};':"\|,.<>/?"#;

/// Verified against when the user does not exist, so both cases take as long.
pub const DUMMY_HASH: &str = "+hqSD+OdqiikfDuVVoz6qQ==:0xoPvEeN+YkuYjHHC/HypEEvTZkaPYg9sHHBGCKm0n8=";

fn hash_with_salt(password: &str, salt: &[u8]) -> Option<[u8; HASH_SIZE]> {
    let params = Params::new(MEMORY_KIB, ITERATIONS, PARALLELISM, Some(HASH_SIZE)).ok()?;
    let mut hash = [0u8; HASH_SIZE];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, &mut hash)
        .ok()?;
    Some(hash)
}

/// Slow on purpose: call from a blocking thread.
pub fn hash(password: &str) -> String {
    let mut salt = [0u8; SALT_SIZE];
    getrandom::fill(&mut salt).expect("no random source");
    let hash = hash_with_salt(password, &salt).expect("argon2 parameters are valid");
    format!("{}:{}", STANDARD.encode(salt), STANDARD.encode(hash))
}

/// Slow on purpose: call from a blocking thread.
pub fn verify(password: &str, stored: &str) -> bool {
    let Some((salt, expected)) = stored.split_once(':') else {
        return false;
    };
    let (Ok(salt), Ok(expected)) = (STANDARD.decode(salt), STANDARD.decode(expected)) else {
        return false;
    };
    hash_with_salt(password, &salt).is_some_and(|actual| constant_time_eq(&actual, &expected))
}

/// The rule for a new password: `min_length` characters or more, a lowercase and an uppercase letter,
/// and a digit or a special character.
pub fn is_valid(password: &str, min_length: u32) -> bool {
    password.chars().count() >= min_length as usize
        && password.chars().any(|c| c.is_ascii_lowercase())
        && password.chars().any(|c| c.is_ascii_uppercase())
        && password
            .chars()
            .any(|c| c.is_ascii_digit() || SPECIAL_CHARACTERS.contains(c))
}

const GENERATED_LENGTH: usize = 14;

/// A random password that passes `is_valid`: 14 characters or `min_length` when longer, at least one
/// lowercase and one uppercase letter, a digit and a special character.
pub fn generate(min_length: u32) -> String {
    let length = GENERATED_LENGTH.max(min_length as usize);
    const LOWER: &str = "abcdefghijklmnopqrstuvwxyz";
    const UPPER: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    const DIGITS: &str = "0123456789";
    let all: Vec<char> = [LOWER, UPPER, DIGITS, SPECIAL_CHARACTERS].concat().chars().collect();
    let pick = |set: &[char]| set[random_below(set.len())];

    let mut password: Vec<char> = [LOWER, UPPER, DIGITS, SPECIAL_CHARACTERS]
        .iter()
        .map(|set| pick(&set.chars().collect::<Vec<_>>()))
        .collect();
    while password.len() < length {
        password.push(pick(&all));
    }
    // Fisher-Yates, so the required characters are not always first.
    for i in (1..password.len()).rev() {
        password.swap(i, random_below(i + 1));
    }
    password.into_iter().collect()
}

/// Uniform in `0..bound`, by rejection.
fn random_below(bound: usize) -> usize {
    let bound = bound as u32;
    let zone = u32::MAX - u32::MAX % bound;
    loop {
        let mut bytes = [0u8; 4];
        getrandom::fill(&mut bytes).expect("no random source");
        let value = u32::from_le_bytes(bytes);
        if value < zone {
            return (value % bound) as usize;
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |difference, (x, y)| difference | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_its_own_hashes() {
        let stored = hash("secret");
        assert!(verify("secret", &stored));
        assert!(!verify("Secret", &stored));
        assert!(!verify("secret", "not a hash"));
    }

    #[test]
    fn new_passwords_follow_the_rule() {
        assert!(is_valid("Correct-horse-battery", 14));
        assert!(is_valid("Correcthorsebattery7", 14));
        assert!(!is_valid("", 14));
        assert!(!is_valid("Short-pass-1", 14));
        assert!(!is_valid("no-uppercase-here-1", 14));
        assert!(!is_valid("NO-LOWERCASE-HERE-1", 14));
        assert!(!is_valid("NoDigitNorSpecialHere", 14));
    }

    #[test]
    fn generated_passwords_are_valid_and_differ() {
        let first = generate(14);
        for _ in 0..100 {
            let password = generate(14);
            assert_eq!(password.chars().count(), GENERATED_LENGTH);
            assert!(is_valid(&password, 14), "{password}");
            assert!(password.chars().any(|c| c.is_ascii_digit()), "{password}");
            assert!(password.chars().any(|c| SPECIAL_CHARACTERS.contains(c)), "{password}");
        }
        assert_ne!(first, generate(14));
    }
}
