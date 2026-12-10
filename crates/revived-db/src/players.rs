//! Account storage (`players` + `player_hwids`).
//!
//! Every method takes the pool from [`crate::Db`]; there is no global state, so a test or a second
//! server can hold its own database. Mutating methods that touch more than one table run in a
//! transaction, which is why creating an account with a hardware binding is atomic.

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, Transaction};

use crate::error::{is_unique_violation, Error, Result};
use crate::hwid::HwidKey;
use crate::model::{
    normalize_hwid_label, normalize_name, normalize_username, HwidBinding, NewPlayer, Player, Role,
    MAX_DISPLAY_NAME_LEN, MAX_PAGE_SIZE,
};
use crate::password::{hash_password, verify_password};
use crate::Db;

const PLAYER_COLUMNS: &str =
    "id, username, display_name, role, banned, banned_until, ban_reason, created_at, last_seen_at";
const PLAYER_COLUMNS_QUALIFIED: &str = "p.id, p.username, p.display_name, p.role, p.banned, \
     p.banned_until, p.ban_reason, p.created_at, p.last_seen_at";
const BINDING_COLUMNS: &str = "player_id, hwid, label, first_seen_at, last_seen_at, revoked_at";

/// Account operations. Obtain one with [`crate::Db::players`].
pub struct Players<'a> {
    db: &'a Db,
}

impl<'a> Players<'a> {
    pub(crate) fn new(db: &'a Db) -> Self {
        Self { db }
    }

    /// Create an account, optionally with a password and a hardware binding in the same
    /// transaction.
    ///
    /// * `username` is trimmed and lowercased; `display_name` defaults to it.
    /// * A password is hashed with Argon2id; the plaintext is never stored.
    /// * If the hardware id is already active on another account, nothing is written and
    ///   [`Error::HwidAlreadyBound`] is returned.
    pub async fn create(&self, new: NewPlayer) -> Result<Player> {
        let username = normalize_username(&new.username)?;
        let display_source = new.display_name.as_deref().unwrap_or(new.username.trim());
        let display_name = normalize_name(display_source, "display_name", MAX_DISPLAY_NAME_LEN)?;
        let label = match &new.hwid {
            Some((_, label)) => normalize_hwid_label(label.as_deref())?,
            None => None,
        };
        let password_hash = new.password.as_deref().map(hash_password).transpose()?;

        let mut tx = self.db.pool.begin().await?;
        let player = sqlx::query_as::<_, Player>(&format!(
            "insert into players (username, display_name, role, password_hash) \
             values ($1, $2, $3, $4) returning {PLAYER_COLUMNS}"
        ))
        .bind(&username)
        .bind(&display_name)
        .bind(new.role.as_i16())
        .bind(password_hash.as_deref())
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| {
            if is_unique_violation(&error, "players_username_key") {
                Error::UsernameTaken(username.clone())
            } else {
                error.into()
            }
        })?;

        if let Some((hwid, _)) = &new.hwid {
            insert_binding(&mut tx, player.id, hwid, label.as_deref()).await?;
        }
        tx.commit().await?;
        Ok(player)
    }

    /// Fetch a player by id.
    pub async fn get(&self, player_id: i64) -> Result<Option<Player>> {
        sqlx::query_as::<_, Player>(&format!(
            "select {PLAYER_COLUMNS} from players where id = $1"
        ))
        .bind(player_id)
        .fetch_optional(&self.db.pool)
        .await
        .map_err(Into::into)
    }

    /// Find an account by login name. Case-insensitive for ASCII, like the canonical column.
    pub async fn find_by_username(&self, username: &str) -> Result<Option<Player>> {
        let username = username.trim().to_ascii_lowercase();
        if username.is_empty() {
            return Ok(None);
        }
        sqlx::query_as::<_, Player>(&format!(
            "select {PLAYER_COLUMNS} from players where username = $1"
        ))
        .bind(username)
        .fetch_optional(&self.db.pool)
        .await
        .map_err(Into::into)
    }

    /// Find the account whose *active* hardware binding is `hwid`.
    pub async fn find_by_hwid(&self, hwid: &HwidKey) -> Result<Option<Player>> {
        sqlx::query_as::<_, Player>(&format!(
            "select {PLAYER_COLUMNS_QUALIFIED} \
             from players p \
             join player_hwids h on h.player_id = p.id \
             where h.hwid = $1 and h.revoked_at is null \
             limit 1"
        ))
        .bind(hwid.as_slice())
        .fetch_optional(&self.db.pool)
        .await
        .map_err(Into::into)
    }

    /// Page through accounts by id (admin tools). `limit` is clamped to
    /// `1..=`[`MAX_PAGE_SIZE`]; negative offsets become 0.
    pub async fn list(&self, limit: i64, offset: i64) -> Result<Vec<Player>> {
        let limit = limit.clamp(1, MAX_PAGE_SIZE);
        let offset = offset.max(0);
        sqlx::query_as::<_, Player>(&format!(
            "select {PLAYER_COLUMNS} from players order by id limit $1 offset $2"
        ))
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.db.pool)
        .await
        .map_err(Into::into)
    }

    /// Number of accounts.
    pub async fn count(&self) -> Result<i64> {
        sqlx::query_scalar("select count(*) from players")
            .fetch_one(&self.db.pool)
            .await
            .map_err(Into::into)
    }

    /// Mark an account as seen now. Returns `false` if the id does not exist.
    ///
    /// Call this on login and on a timer (for example every 30 s), not on every packet: one UPDATE
    /// per player per period is cheap, one per packet is not.
    pub async fn touch(&self, player_id: i64) -> Result<bool> {
        let result = sqlx::query("update players set last_seen_at = now() where id = $1")
            .bind(player_id)
            .execute(&self.db.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Touch many accounts in one statement (`WHERE id = ANY($1)`), for the server's periodic sweep.
    /// Returns how many rows existed.
    pub async fn touch_many(&self, player_ids: &[i64]) -> Result<u64> {
        if player_ids.is_empty() {
            return Ok(0);
        }
        let result = sqlx::query("update players set last_seen_at = now() where id = any($1)")
            .bind(player_ids)
            .execute(&self.db.pool)
            .await?;
        Ok(result.rows_affected())
    }

    /// Bind an account to a machine, revoking the account's previous active binding.
    ///
    /// The new key must not be active on another account ([`Error::HwidAlreadyBound`]); revoke that
    /// account's binding first if this is a deliberate hardware transfer. Re-binding the same key is
    /// idempotent and only refreshes its `last_seen_at`.
    pub async fn bind_hwid(
        &self,
        player_id: i64,
        hwid: &HwidKey,
        label: Option<&str>,
    ) -> Result<()> {
        let label = normalize_hwid_label(label)?;
        let mut tx = self.db.pool.begin().await?;

        // Lock the account so two concurrent binds of the same player cannot both revoke/insert.
        let exists =
            sqlx::query_scalar::<_, i64>("select id from players where id = $1 for update")
                .bind(player_id)
                .fetch_optional(&mut *tx)
                .await?;
        if exists.is_none() {
            return Err(Error::PlayerNotFound(player_id));
        }

        // One active machine per account: history rows (revoked_at set) are kept.
        sqlx::query(
            "update player_hwids set revoked_at = now() \
             where player_id = $1 and hwid <> $2 and revoked_at is null",
        )
        .bind(player_id)
        .bind(hwid.as_slice())
        .execute(&mut *tx)
        .await?;

        insert_binding(&mut tx, player_id, hwid, label.as_deref()).await?;

        sqlx::query("update players set last_seen_at = now() where id = $1")
            .bind(player_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// The account's current machine binding, if any.
    pub async fn active_hwid(&self, player_id: i64) -> Result<Option<HwidBinding>> {
        sqlx::query_as::<_, HwidBinding>(&format!(
            "select {BINDING_COLUMNS} from player_hwids \
             where player_id = $1 and revoked_at is null \
             order by last_seen_at desc limit 1"
        ))
        .bind(player_id)
        .fetch_optional(&self.db.pool)
        .await
        .map_err(Into::into)
    }

    /// Every binding of an account, newest first, including revoked history.
    pub async fn hwid_bindings(&self, player_id: i64) -> Result<Vec<HwidBinding>> {
        sqlx::query_as::<_, HwidBinding>(&format!(
            "select {BINDING_COLUMNS} from player_hwids \
             where player_id = $1 order by first_seen_at desc"
        ))
        .bind(player_id)
        .fetch_all(&self.db.pool)
        .await
        .map_err(Into::into)
    }

    /// Is this exact machine the account's active binding? Refreshes its `last_seen_at` when true.
    pub async fn verify_hwid(&self, player_id: i64, hwid: &HwidKey) -> Result<bool> {
        let found = sqlx::query_scalar::<_, i64>(
            "update player_hwids set last_seen_at = now() \
             where player_id = $1 and hwid = $2 and revoked_at is null \
             returning player_id",
        )
        .bind(player_id)
        .bind(hwid.as_slice())
        .fetch_optional(&self.db.pool)
        .await?;
        Ok(found.is_some())
    }

    /// Revoke one binding. Returns `false` if it was not active.
    pub async fn revoke_hwid(&self, player_id: i64, hwid: &HwidKey) -> Result<bool> {
        let result = sqlx::query(
            "update player_hwids set revoked_at = now() \
             where player_id = $1 and hwid = $2 and revoked_at is null",
        )
        .bind(player_id)
        .bind(hwid.as_slice())
        .execute(&self.db.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Ban an account. `until = None` means permanently.
    pub async fn set_ban(
        &self,
        player_id: i64,
        until: Option<DateTime<Utc>>,
        reason: Option<&str>,
    ) -> Result<()> {
        let reason = normalize_ban_reason(reason)?;
        let result = sqlx::query(
            "update players set banned = true, banned_until = $2, ban_reason = $3 where id = $1",
        )
        .bind(player_id)
        .bind(until)
        .bind(reason.as_deref())
        .execute(&self.db.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(Error::PlayerNotFound(player_id));
        }
        Ok(())
    }

    /// Remove a ban (permanent or temporary).
    pub async fn clear_ban(&self, player_id: i64) -> Result<()> {
        let result = sqlx::query(
            "update players set banned = false, banned_until = null, ban_reason = null \
             where id = $1",
        )
        .bind(player_id)
        .execute(&self.db.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(Error::PlayerNotFound(player_id));
        }
        Ok(())
    }

    /// Change an account's role.
    pub async fn set_role(&self, player_id: i64, role: Role) -> Result<()> {
        let result = sqlx::query("update players set role = $2 where id = $1")
            .bind(player_id)
            .bind(role.as_i16())
            .execute(&self.db.pool)
            .await?;
        if result.rows_affected() == 0 {
            return Err(Error::PlayerNotFound(player_id));
        }
        Ok(())
    }

    /// Set (or replace) an account password. The plaintext is hashed before the UPDATE.
    pub async fn set_password(&self, player_id: i64, password: &str) -> Result<()> {
        let hash = hash_password(password)?;
        let result = sqlx::query("update players set password_hash = $2 where id = $1")
            .bind(player_id)
            .bind(hash)
            .execute(&self.db.pool)
            .await?;
        if result.rows_affected() == 0 {
            return Err(Error::PlayerNotFound(player_id));
        }
        Ok(())
    }

    /// Remove an account password, leaving the account HWID-only (or password-less).
    pub async fn clear_password(&self, player_id: i64) -> Result<()> {
        let result = sqlx::query("update players set password_hash = null where id = $1")
            .bind(player_id)
            .execute(&self.db.pool)
            .await?;
        if result.rows_affected() == 0 {
            return Err(Error::PlayerNotFound(player_id));
        }
        Ok(())
    }

    /// Check a password. `false` when the account has no password or the password is wrong.
    pub async fn verify_password(&self, player_id: i64, password: &str) -> Result<bool> {
        let stored: Option<Option<String>> =
            sqlx::query_scalar("select password_hash from players where id = $1")
                .bind(player_id)
                .fetch_optional(&self.db.pool)
                .await?;
        match stored {
            None => Err(Error::PlayerNotFound(player_id)),
            Some(None) => Ok(false),
            Some(Some(phc)) => verify_password(password, &phc),
        }
    }

    /// Save the place a player left from (B125), so the next join can put them back there.
    ///
    /// Rejects a non-finite coordinate (NaN/inf): PostgreSQL stores NaN happily, and the client
    /// would then get a destination it cannot move to.
    pub async fn save_position(&self, player_id: i64, pos: [f64; 3]) -> Result<()> {
        if !pos.iter().all(|c| c.is_finite()) {
            return Err(Error::invalid("position", "must be finite"));
        }
        let result =
            sqlx::query("update players set last_x = $2, last_y = $3, last_z = $4 where id = $1")
                .bind(player_id)
                .bind(pos[0])
                .bind(pos[1])
                .bind(pos[2])
                .execute(&self.db.pool)
                .await?;
        if result.rows_affected() == 0 {
            return Err(Error::PlayerNotFound(player_id));
        }
        Ok(())
    }

    /// The last saved place of an account (B125); `None` if the player never left one.
    pub async fn position(&self, player_id: i64) -> Result<Option<[f64; 3]>> {
        let row: Option<(Option<f64>, Option<f64>, Option<f64>)> =
            sqlx::query_as("select last_x, last_y, last_z from players where id = $1")
                .bind(player_id)
                .fetch_optional(&self.db.pool)
                .await?;
        match row {
            None => Err(Error::PlayerNotFound(player_id)),
            Some((Some(x), Some(y), Some(z))) => Ok(Some([x, y, z])),
            // NULL (never saved) or a row from before the migration.
            _ => Ok(None),
        }
    }

    /// Delete an account and, by cascade, its characters and binding history.
    /// Returns `false` if the id did not exist.
    pub async fn delete(&self, player_id: i64) -> Result<bool> {
        let result = sqlx::query("delete from players where id = $1")
            .bind(player_id)
            .execute(&self.db.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// The raw pool, for a query this API does not cover yet. Prefer the typed methods: they keep
    /// SQL out of the rest of the workspace.
    pub fn pool(&self) -> &PgPool {
        &self.db.pool
    }
}

/// Insert or re-activate one binding. Shared by `create` and `bind_hwid` so the conflict mapping
/// (active HWID on another account) is identical in both paths.
async fn insert_binding(
    tx: &mut Transaction<'_, Postgres>,
    player_id: i64,
    hwid: &HwidKey,
    label: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "insert into player_hwids (player_id, hwid, label) values ($1, $2, $3) \
         on conflict (player_id, hwid) do update \
         set revoked_at = null, last_seen_at = now(), \
             label = coalesce(excluded.label, player_hwids.label)",
    )
    .bind(player_id)
    .bind(hwid.as_slice())
    .bind(label)
    .execute(&mut **tx)
    .await
    .map_err(|error| {
        if is_unique_violation(&error, "player_hwids_active_key") {
            Error::HwidAlreadyBound
        } else {
            error.into()
        }
    })?;
    Ok(())
}

fn normalize_ban_reason(reason: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = reason else { return Ok(None) };
    let reason = raw.trim();
    if reason.is_empty() {
        return Ok(None);
    }
    if reason.chars().count() > 200 {
        return Err(Error::invalid(
            "ban_reason",
            "must be at most 200 characters",
        ));
    }
    if reason.chars().any(char::is_control) {
        return Err(Error::invalid(
            "ban_reason",
            "must not contain control characters",
        ));
    }
    Ok(Some(reason.to_string()))
}
