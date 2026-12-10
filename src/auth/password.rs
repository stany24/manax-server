//! Argon2id with the C# server's parameters and format (`base64(salt):base64(hash)`), so imported users keep their
//! passwords.

use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;

const MEMORY_KIB: u32 = 30_000;
const ITERATIONS: u32 = 4;
const PARALLELISM: u32 = 2;
const SALT_SIZE: usize = 16;
const HASH_SIZE: usize = 32;

const MIN_LENGTH: usize = 14;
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

/// The C# server's production rule for a new password: 14 characters or more, a lowercase and an uppercase letter,
/// and a digit or a special character.
pub fn is_valid(password: &str) -> bool {
    password.chars().count() >= MIN_LENGTH
        && password.chars().any(|c| c.is_ascii_lowercase())
        && password.chars().any(|c| c.is_ascii_uppercase())
        && password
            .chars()
            .any(|c| c.is_ascii_digit() || SPECIAL_CHARACTERS.contains(c))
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
    fn new_passwords_follow_the_csharp_rule() {
        assert!(is_valid("Correct-horse-battery"));
        assert!(is_valid("Correcthorsebattery7"));
        assert!(!is_valid(""));
        assert!(!is_valid("Short-pass-1"));
        assert!(!is_valid("no-uppercase-here-1"));
        assert!(!is_valid("NO-LOWERCASE-HERE-1"));
        assert!(!is_valid("NoDigitNorSpecialHere"));
    }
}
