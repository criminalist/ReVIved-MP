//! PostgreSQL storage for ReVIved accounts, characters and hardware bindings.
//!
//! This crate is the **only** place that knows SQL. The server (and later the hub, tools and bot)
//! depend on this API instead of opening their own connections, so schema changes, pooling,
//! migrations, password hashing and the HWID policy stay in one module.
//!
//! # What is stored
//!
//! * `players` — one row per account: canonical username, display name, role, ban state, password
//!   hash (optional), timestamps.
//! * `characters` — up to 8 per player: slot, name, appearance JSONB. Soft-deleted rows keep
//!   history while freeing the slot and name.
//! * `player_hwids` — binding history. An account has at most one *active* machine; revoked rows
//!   stay for support. A partial unique index permits one active account per machine (anti-sharing).
//!
//! # Quick start (async)
//!
//! ```no_run
//! # async fn example() -> revived_db::Result<()> {
//! use revived_db::{Db, DbConfig, Hwid, HwidPepper, NewPlayer};
//!
//! let cfg = DbConfig::from_env()?;          // REVIVED_DATABASE_URL=postgres://...
//! let db = Db::open(&cfg).await?;           // connect + embedded migrations
//!
//! let pepper = HwidPepper::from_env("REVIVED_HWID_PEPPER")?;
//! let machine = pepper.key(&Hwid::current()?);
//!
//! let player = match db.players().find_by_hwid(&machine).await? {
//!     Some(player) => player,
//!     None => db
//!         .players()
//!         .create(NewPlayer::new("new-player").bind_hwid(machine, Some("PC")))
//!         .await?,
//! };
//! db.players().touch(player.id).await?;
//! # Ok(()) }
//! ```
//!
//! # Quick start (the current synchronous server)
//!
//! [`BlockingDb`] owns a small Tokio runtime and mirrors the async API:
//!
//! ```no_run
//! use revived_db::{BlockingDb, DbConfig};
//!
//! let cfg = DbConfig::from_env()?;
//! let db = BlockingDb::open(&cfg)?;
//! let player = db.players().find_by_username("choccy")?;
//! # let _ = player;
//! # Ok::<(), revived_db::Error>(())
//! ```
//!
//! # Performance
//!
//! The pool is bounded (16 connections by default), prepared statements are cached per connection,
//! every lookup has an index, and bulk operations such as [`Players::touch_many`] use one statement
//! for the whole batch. List calls clamp their page size. The hot path is a login (one indexed
//! lookup) plus a periodic touch; packet handling never touches the database directly.
//!
//! # Security
//!
//! * Passwords: Argon2id PHC strings, never plaintext.
//! * HWID: the client sends a SHA-256 fingerprint; the server stores
//!   `HMAC-SHA-256(pepper, fingerprint)`. The pepper lives in the environment/secret manager, not in
//!   the database. Do not log [`HwidPepper`] or [`HwidKey`]; their `Debug` output is redacted.
//! * URLs: [`DbConfig`]'s `Debug` redacts the password, so a config dump is safe to paste in a log.
//!
//! # Migrations
//!
//! `migrations/` is embedded with `sqlx::migrate!`. [`Db::open`] applies pending migrations by
//! default (`auto_migrate = true`); [`Db::connect`] leaves the schema alone for a process that only
//! reads. sqlx records checksums in `_sqlx_migrations`, so an edited migration is refused.

#![warn(missing_docs)]

mod blocking;
mod characters;
mod config;
mod error;
mod hwid;
mod model;
mod password;
mod players;

use std::fmt;
use std::str::FromStr;

use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::PgPool;

pub use blocking::{BlockingCharacters, BlockingDb, BlockingPlayers};
pub use characters::Characters;
pub use config::{
    DbConfig, DEFAULT_ACQUIRE_TIMEOUT, DEFAULT_APPLICATION_NAME, DEFAULT_IDLE_TIMEOUT,
    DEFAULT_MAX_CONNECTIONS, DEFAULT_MAX_LIFETIME, DEFAULT_MIN_CONNECTIONS,
    DEFAULT_STATEMENT_CACHE,
};
pub use error::{Error, Result};
pub use hwid::{Hwid, HwidError, HwidKey, HwidPepper, HWID_HEX_LEN, HWID_LEN};
pub use model::{
    Character, HwidBinding, NewCharacter, NewPlayer, Player, Role, MAX_CHARACTER_NAME_LEN,
    MAX_CHARACTER_SLOTS, MAX_DISPLAY_NAME_LEN, MAX_HWID_LABEL_LEN, MAX_PAGE_SIZE, MAX_USERNAME_LEN,
    MIN_USERNAME_LEN,
};
pub use password::{hash_password, verify_password, MAX_PASSWORD_LEN, MIN_PASSWORD_LEN};
pub use players::Players;

/// The schema bundled with this build.
static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// A connection pool and the repositories that use it.
///
/// `Db` is `Clone` (the pool is shared), cheap to pass around, and safe to use from many tasks.
#[derive(Clone)]
pub struct Db {
    pool: PgPool,
}

impl Db {
    /// Connect and verify that PostgreSQL answers.
    ///
    /// The schema is not touched; use [`Db::migrate`] or [`Db::open`] for that. Errors while
    /// reaching the server are returned as [`Error::Unavailable`] so a supervisor can distinguish
    /// "database down" from a bad query.
    pub async fn connect(cfg: &DbConfig) -> Result<Self> {
        cfg.validate()?;
        let options = PgConnectOptions::from_str(cfg.url.trim())
            .map_err(|error| Error::Config(format!("invalid PostgreSQL URL: {error}")))?
            .application_name(&cfg.application_name)
            .statement_cache_capacity(cfg.statement_cache);

        let pool = PgPoolOptions::new()
            .max_connections(cfg.max_connections)
            .min_connections(cfg.min_connections)
            .acquire_timeout(cfg.acquire_timeout)
            .idle_timeout(cfg.idle_timeout)
            .max_lifetime(cfg.max_lifetime)
            .connect_with(options)
            .await
            .map_err(|error| match error {
                sqlx::Error::PoolTimedOut => {
                    Error::Unavailable("timed out waiting for a PostgreSQL connection".into())
                }
                other => Error::Sqlx(other),
            })?;

        let db = Self { pool };
        db.health().await?;
        Ok(db)
    }

    /// Connect and apply pending migrations if [`DbConfig::auto_migrate`] is set (the default).
    pub async fn open(cfg: &DbConfig) -> Result<Self> {
        let db = Self::connect(cfg).await?;
        if cfg.auto_migrate {
            db.migrate().await?;
        }
        Ok(db)
    }

    /// Apply every migration that is not in `_sqlx_migrations` yet.
    ///
    /// Safe to call from several processes at once: sqlx takes an advisory lock and re-checks.
    pub async fn migrate(&self) -> Result<()> {
        MIGRATOR.run(&self.pool).await?;
        Ok(())
    }

    /// Round-trip `SELECT 1`; useful for a health endpoint or a startup check.
    pub async fn health(&self) -> Result<()> {
        sqlx::query("select 1").execute(&self.pool).await?;
        Ok(())
    }

    /// Close all connections. In-flight queries finish first.
    pub async fn close(self) {
        self.pool.close().await;
    }

    /// Account repository.
    pub fn players(&self) -> Players<'_> {
        Players::new(self)
    }

    /// Character repository.
    pub fn characters(&self) -> Characters<'_> {
        Characters::new(self)
    }

    /// The underlying pool, for an advanced query this API does not cover yet.
    ///
    /// This is an escape hatch: prefer the typed repositories so SQL does not spread through the
    /// workspace and schema changes stay local.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Take the pool out (for an existing sqlx-based module).
    pub fn into_pool(self) -> PgPool {
        self.pool
    }
}

impl fmt::Debug for Db {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Db")
            .field("connections", &self.pool.size())
            .finish()
    }
}
