//! Password hashing for accounts that use a password in addition to (or instead of) an HWID.
//!
//! Passwords are hashed with Argon2id and stored as a PHC string, so parameters can be upgraded
//! later without a schema change. The repository API never returns the hash; [`crate::Players`]
//! exposes `set_password`, `clear_password` and `verify_password` instead.

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;

use crate::error::{Error, Result};

/// Minimum accepted password length. Short passwords are rejected here rather than at the protocol
/// layer so every caller (server, tools, tests) uses the same rule.
pub const MIN_PASSWORD_LEN: usize = 8;
/// Maximum accepted password length. Argon2 itself can take more, but a cap keeps a malicious
/// client from making the server hash megabytes of input.
pub const MAX_PASSWORD_LEN: usize = 256;

/// Hash a password with Argon2id (default parameters) and return its PHC string.
pub fn hash_password(password: &str) -> Result<String> {
    validate_password(password)?;
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|error| Error::Password(format!("cannot hash the password: {error}")))
}

/// Verify a password against a PHC string. A malformed stored hash is an error, not a mismatch:
/// that usually means the database was edited by hand and should be visible in logs.
pub fn verify_password(password: &str, phc: &str) -> Result<bool> {
    let parsed = PasswordHash::new(phc)
        .map_err(|error| Error::Password(format!("stored hash is malformed: {error}")))?;
    Ok(Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok())
}

fn validate_password(password: &str) -> Result<()> {
    let length = password.chars().count();
    if length < MIN_PASSWORD_LEN {
        return Err(Error::Password(format!(
            "must be at least {MIN_PASSWORD_LEN} characters"
        )));
    }
    if length > MAX_PASSWORD_LEN {
        return Err(Error::Password(format!(
            "must be at most {MAX_PASSWORD_LEN} characters"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_and_verifies() {
        let hash = hash_password("correct horse battery staple").unwrap();
        assert!(hash.starts_with("$argon2id$"), "{hash}");
        assert!(verify_password("correct horse battery staple", &hash).unwrap());
        assert!(!verify_password("wrong password", &hash).unwrap());
    }

    #[test]
    fn salts_are_random() {
        let a = hash_password("same password").unwrap();
        let b = hash_password("same password").unwrap();
        assert_ne!(a, b);
        assert!(verify_password("same password", &a).unwrap());
        assert!(verify_password("same password", &b).unwrap());
    }

    #[test]
    fn short_and_long_passwords_are_rejected() {
        assert!(hash_password("short").is_err());
        assert!(hash_password(&"x".repeat(MAX_PASSWORD_LEN + 1)).is_err());
    }

    #[test]
    fn malformed_stored_hash_is_an_error() {
        assert!(verify_password("x", "not-a-phc-string").is_err());
    }
}
