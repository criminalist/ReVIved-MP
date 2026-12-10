//! Blocking facade for callers that are not async yet (the current UDP server).
//!
//! It owns a small multi-thread Tokio runtime, so the server can keep its synchronous tick loop
//! and still use sqlx's pool. Prefer the async [`crate::Db`] in new code; this module is a bridge,
//! not a second implementation: every method runs the async repository method on the runtime.

use std::future::Future;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use tokio::runtime::{Builder, Runtime};

use crate::error::{Error, Result};
use crate::model::{Character, HwidBinding, NewCharacter, NewPlayer, Player, Role};
use crate::Db;

/// A [`Db`] plus a dedicated Tokio runtime.
///
/// ```
/// use revived_db::{BlockingDb, DbConfig};
///
/// # fn example() -> revived_db::Result<()> {
/// let cfg = DbConfig::from_env()?;
/// let db = BlockingDb::open(&cfg)?;
/// db.health()?;
/// let _ = db.players().find_by_username("choccy")?;
/// # Ok(()) }
/// ```
pub struct BlockingDb {
    db: Db,
    rt: Runtime,
}

impl BlockingDb {
    /// Connect and migrate (honouring [`DbConfig::auto_migrate`]).
    pub fn open(cfg: &crate::DbConfig) -> Result<Self> {
        Self::build(cfg, true)
    }

    /// Connect without touching the schema; see [`Db::connect`].
    pub fn connect(cfg: &crate::DbConfig) -> Result<Self> {
        Self::build(cfg, false)
    }

    fn build(cfg: &crate::DbConfig, migrate: bool) -> Result<Self> {
        let rt = Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("revived-db")
            .build()
            .map_err(|error| {
                Error::Config(format!("cannot start the database runtime: {error}"))
            })?;
        let db = if migrate {
            rt.block_on(Db::open(cfg))?
        } else {
            rt.block_on(Db::connect(cfg))?
        };
        Ok(Self { db, rt })
    }

    /// The async handle, for a method the wrappers below do not mirror.
    pub fn db(&self) -> &Db {
        &self.db
    }

    /// Run any future on the database runtime.
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.rt.block_on(future)
    }

    /// Apply migrations.
    pub fn migrate(&self) -> Result<()> {
        self.block_on(self.db.migrate())
    }

    /// Round-trip `SELECT 1`.
    pub fn health(&self) -> Result<()> {
        self.block_on(self.db.health())
    }

    /// Account repository.
    pub fn players(&self) -> BlockingPlayers<'_> {
        BlockingPlayers { owner: self }
    }

    /// Character repository.
    pub fn characters(&self) -> BlockingCharacters<'_> {
        BlockingCharacters { owner: self }
    }

    /// Close the pool and stop the runtime. Call this on a clean shutdown so PostgreSQL sees the
    /// connections close instead of timing them out.
    pub fn shutdown(self) -> Result<()> {
        let Self { db, rt } = self;
        rt.block_on(db.close());
        rt.shutdown_timeout(Duration::from_secs(5));
        Ok(())
    }
}

macro_rules! blocking_methods {
    ($repo:ident, $( fn $name:ident($($arg:ident: $ty:ty),*) -> $ret:ty; )*) => {
        $(
            /// Blocking mirror of the async repository method of the same name.
            pub fn $name(&self $(, $arg: $ty)*) -> $ret {
                self.owner.block_on(self.owner.db.$repo().$name($($arg),*))
            }
        )*
    };
}

/// Blocking account operations.
pub struct BlockingPlayers<'a> {
    owner: &'a BlockingDb,
}

impl BlockingPlayers<'_> {
    blocking_methods! { players,
        fn create(new: NewPlayer) -> Result<Player>;
        fn get(player_id: i64) -> Result<Option<Player>>;
        fn find_by_username(username: &str) -> Result<Option<Player>>;
        fn find_by_hwid(hwid: &crate::HwidKey) -> Result<Option<Player>>;
        fn list(limit: i64, offset: i64) -> Result<Vec<Player>>;
        fn count() -> Result<i64>;
        fn touch(player_id: i64) -> Result<bool>;
        fn touch_many(player_ids: &[i64]) -> Result<u64>;
        fn bind_hwid(player_id: i64, hwid: &crate::HwidKey, label: Option<&str>) -> Result<()>;
        fn active_hwid(player_id: i64) -> Result<Option<HwidBinding>>;
        fn hwid_bindings(player_id: i64) -> Result<Vec<HwidBinding>>;
        fn verify_hwid(player_id: i64, hwid: &crate::HwidKey) -> Result<bool>;
        fn revoke_hwid(player_id: i64, hwid: &crate::HwidKey) -> Result<bool>;
        fn set_ban(player_id: i64, until: Option<DateTime<Utc>>, reason: Option<&str>) -> Result<()>;
        fn clear_ban(player_id: i64) -> Result<()>;
        fn set_role(player_id: i64, role: Role) -> Result<()>;
        fn set_password(player_id: i64, password: &str) -> Result<()>;
        fn clear_password(player_id: i64) -> Result<()>;
        fn verify_password(player_id: i64, password: &str) -> Result<bool>;
        fn save_position(player_id: i64, pos: [f64; 3]) -> Result<()>;
        fn position(player_id: i64) -> Result<Option<[f64; 3]>>;
        fn delete(player_id: i64) -> Result<bool>;
    }
}

/// Blocking character operations.
pub struct BlockingCharacters<'a> {
    owner: &'a BlockingDb,
}

impl BlockingCharacters<'_> {
    blocking_methods! { characters,
        fn create(new: NewCharacter) -> Result<Character>;
        fn get(character_id: i64) -> Result<Option<Character>>;
        fn get_for_player(player_id: i64, character_id: i64) -> Result<Option<Character>>;
        fn list_for_player(player_id: i64) -> Result<Vec<Character>>;
        fn count_for_player(player_id: i64) -> Result<i64>;
        fn update_appearance(player_id: i64, character_id: i64, appearance: &Value) -> Result<Character>;
        fn rename(player_id: i64, character_id: i64, name: &str) -> Result<Character>;
        fn move_slot(player_id: i64, character_id: i64, slot: i16) -> Result<Character>;
        fn mark_played(character_id: i64) -> Result<bool>;
        fn delete(player_id: i64, character_id: i64) -> Result<bool>;
        fn purge(character_id: i64) -> Result<bool>;
    }
}
