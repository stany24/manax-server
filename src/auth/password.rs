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

/// Verified against when the user does not exist, so both cases take as long.
pub(super) const DUMMY_HASH: &str = "+hqSD+OdqiikfDuVVoz6qQ==:0xoPvEeN+YkuYjHHC/HypEEvTZkaPYg9sHHBGCKm0n8=";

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
}
