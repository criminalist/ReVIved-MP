//! Errors returned by the database API.
//!
//! Callers match on [`Error`] instead of `sqlx::Error`: the rest of the workspace must not need to
//! know which driver the DB module uses. Unique/FK violations are translated into the specific
//! conflict variants, so a login can say "name taken" without parsing SQLSTATE or constraint text.

use thiserror::Error;

use crate::hwid::HwidError;

/// Result alias used by every public database method.
pub type Result<T> = std::result::Result<T, Error>;

/// Everything the DB module can fail with.
#[derive(Debug, Error)]
pub enum Error {
    /// The configuration is missing, malformed or internally inconsistent.
    #[error("database configuration: {0}")]
    Config(String),
    /// The PostgreSQL driver failed (connection, query, decode, ...).
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
    /// A migration could not be applied.
    #[error("database migration failed: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    /// A value supplied by the caller does not fit the schema.
    #[error("invalid {field}: {reason}")]
    Invalid {
        /// Field name, e.g. `username`.
        field: &'static str,
        /// Human-readable reason.
        reason: String,
    },
    /// No player has this id.
    #[error("player {0} does not exist")]
    PlayerNotFound(i64),
    /// No live character has this id (or it belongs to another player).
    #[error("character {0} does not exist")]
    CharacterNotFound(i64),
    /// The canonical username is already used.
    #[error("username {0:?} is already taken")]
    UsernameTaken(String),
    /// A live character with this name already exists.
    #[error("character name {0:?} is already taken")]
    CharacterNameTaken(String),
    /// The requested slot is occupied by another live character of the same player.
    #[error("slot {slot} of player {player_id} is already taken")]
    CharacterSlotTaken {
        /// Owner of the slot.
        player_id: i64,
        /// The occupied slot (1..=8).
        slot: i16,
    },
    /// The hardware id is actively bound to a different account.
    #[error("this hardware id is already bound to another account")]
    HwidAlreadyBound,
    /// Fingerprint collection or parsing failed.
    #[error("hardware id: {0}")]
    Hwid(#[from] HwidError),
    /// Password hashing or verification failed.
    #[error("password: {0}")]
    Password(String),
    /// The pool could not reach PostgreSQL (usually a wrong URL or a stopped server).
    #[error("database is unavailable: {0}")]
    Unavailable(String),
}

impl Error {
    /// Shorthand for a validation failure.
    pub(crate) fn invalid(field: &'static str, reason: impl Into<String>) -> Self {
        Self::Invalid {
            field,
            reason: reason.into(),
        }
    }
}

/// PostgreSQL SQLSTATE for `unique_violation`.
pub(crate) fn is_unique_violation(error: &sqlx::Error, constraint: &str) -> bool {
    match error {
        sqlx::Error::Database(db) => {
            db.code().as_deref() == Some("23505") && db.constraint() == Some(constraint)
        }
        _ => false,
    }
}

/// PostgreSQL SQLSTATE for `foreign_key_violation`.
pub(crate) fn is_foreign_key_violation(error: &sqlx::Error, constraint: &str) -> bool {
    match error {
        sqlx::Error::Database(db) => {
            db.code().as_deref() == Some("23503") && db.constraint() == Some(constraint)
        }
        _ => false,
    }
}
