//! Character storage (`characters`).
//!
//! Characters are soft-deleted: [`Characters::delete`] sets `deleted_at`, which frees the slot and
//! the name for reuse while keeping the row for audit. [`Characters::purge`] is the hard delete for
//! an admin tool.
//!
//! Every mutating method takes both the character id and the owning player id, so a caller cannot
//! accidentally (or maliciously) edit someone else's character by guessing an id.

use serde_json::Value;
use sqlx::PgPool;

use crate::error::{is_foreign_key_violation, is_unique_violation, Error, Result};
use crate::model::{
    normalize_name, validate_appearance, validate_slot, Character, NewCharacter,
    MAX_CHARACTER_NAME_LEN,
};
use crate::Db;

const CHARACTER_COLUMNS: &str = "id, player_id, slot, name, appearance, created_at, updated_at, \
     last_played_at, deleted_at";

/// Character operations. Obtain one with [`crate::Db::characters`].
pub struct Characters<'a> {
    db: &'a Db,
}

impl<'a> Characters<'a> {
    pub(crate) fn new(db: &'a Db) -> Self {
        Self { db }
    }

    /// Create a character in a free slot.
    ///
    /// Errors: [`Error::CharacterNameTaken`], [`Error::CharacterSlotTaken`],
    /// [`Error::PlayerNotFound`], or [`Error::Invalid`] for a bad slot/name/appearance.
    pub async fn create(&self, new: NewCharacter) -> Result<Character> {
        let slot = validate_slot(new.slot)?;
        let name = normalize_name(&new.name, "name", MAX_CHARACTER_NAME_LEN)?;
        validate_appearance(&new.appearance)?;

        sqlx::query_as::<_, Character>(&format!(
            "insert into characters (player_id, slot, name, appearance) \
             values ($1, $2, $3, $4) returning {CHARACTER_COLUMNS}"
        ))
        .bind(new.player_id)
        .bind(slot)
        .bind(&name)
        .bind(&new.appearance)
        .fetch_one(&self.db.pool)
        .await
        .map_err(|error| map_create_error(error, new.player_id, slot, &name))
    }

    /// Fetch a live character by id.
    pub async fn get(&self, character_id: i64) -> Result<Option<Character>> {
        sqlx::query_as::<_, Character>(&format!(
            "select {CHARACTER_COLUMNS} from characters \
             where id = $1 and deleted_at is null"
        ))
        .bind(character_id)
        .fetch_optional(&self.db.pool)
        .await
        .map_err(Into::into)
    }

    /// Fetch a live character only if it belongs to `player_id`.
    pub async fn get_for_player(
        &self,
        player_id: i64,
        character_id: i64,
    ) -> Result<Option<Character>> {
        sqlx::query_as::<_, Character>(&format!(
            "select {CHARACTER_COLUMNS} from characters \
             where id = $1 and player_id = $2 and deleted_at is null"
        ))
        .bind(character_id)
        .bind(player_id)
        .fetch_optional(&self.db.pool)
        .await
        .map_err(Into::into)
    }

    /// All live characters of an account, in slot order.
    pub async fn list_for_player(&self, player_id: i64) -> Result<Vec<Character>> {
        sqlx::query_as::<_, Character>(&format!(
            "select {CHARACTER_COLUMNS} from characters \
             where player_id = $1 and deleted_at is null order by slot"
        ))
        .bind(player_id)
        .fetch_all(&self.db.pool)
        .await
        .map_err(Into::into)
    }

    /// Number of live characters of an account (useful for a slot picker).
    pub async fn count_for_player(&self, player_id: i64) -> Result<i64> {
        sqlx::query_scalar(
            "select count(*) from characters where player_id = $1 and deleted_at is null",
        )
        .bind(player_id)
        .fetch_one(&self.db.pool)
        .await
        .map_err(Into::into)
    }

    /// Replace a character's appearance. Returns the updated row.
    pub async fn update_appearance(
        &self,
        player_id: i64,
        character_id: i64,
        appearance: &Value,
    ) -> Result<Character> {
        validate_appearance(appearance)?;
        sqlx::query_as::<_, Character>(&format!(
            "update characters set appearance = $3 \
             where id = $1 and player_id = $2 and deleted_at is null \
             returning {CHARACTER_COLUMNS}"
        ))
        .bind(character_id)
        .bind(player_id)
        .bind(appearance)
        .fetch_optional(&self.db.pool)
        .await?
        .ok_or(Error::CharacterNotFound(character_id))
    }

    /// Rename a character. The new name must not belong to another live character.
    pub async fn rename(&self, player_id: i64, character_id: i64, name: &str) -> Result<Character> {
        let name = normalize_name(name, "name", MAX_CHARACTER_NAME_LEN)?;
        sqlx::query_as::<_, Character>(&format!(
            "update characters set name = $3 \
             where id = $1 and player_id = $2 and deleted_at is null \
             returning {CHARACTER_COLUMNS}"
        ))
        .bind(character_id)
        .bind(player_id)
        .bind(&name)
        .fetch_optional(&self.db.pool)
        .await
        .map_err(|error| {
            if is_unique_violation(&error, "characters_name_key") {
                Error::CharacterNameTaken(name.clone())
            } else {
                error.into()
            }
        })?
        .ok_or(Error::CharacterNotFound(character_id))
    }

    /// Move a character to another free slot.
    pub async fn move_slot(
        &self,
        player_id: i64,
        character_id: i64,
        slot: i16,
    ) -> Result<Character> {
        let slot = validate_slot(slot)?;
        sqlx::query_as::<_, Character>(&format!(
            "update characters set slot = $3 \
             where id = $1 and player_id = $2 and deleted_at is null \
             returning {CHARACTER_COLUMNS}"
        ))
        .bind(character_id)
        .bind(player_id)
        .bind(slot)
        .fetch_optional(&self.db.pool)
        .await
        .map_err(|error| {
            if is_unique_violation(&error, "characters_player_slot_key") {
                Error::CharacterSlotTaken { player_id, slot }
            } else {
                error.into()
            }
        })?
        .ok_or(Error::CharacterNotFound(character_id))
    }

    /// Record that the character was selected. Called by the server; no ownership check.
    pub async fn mark_played(&self, character_id: i64) -> Result<bool> {
        let result = sqlx::query(
            "update characters set last_played_at = now() \
             where id = $1 and deleted_at is null",
        )
        .bind(character_id)
        .execute(&self.db.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Soft-delete a character, freeing its slot and name. Returns `false` if it was already gone or
    /// belongs to another player.
    pub async fn delete(&self, player_id: i64, character_id: i64) -> Result<bool> {
        let result = sqlx::query(
            "update characters set deleted_at = now() \
             where id = $1 and player_id = $2 and deleted_at is null",
        )
        .bind(character_id)
        .bind(player_id)
        .execute(&self.db.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Hard-delete a character (admin/cleanup tool). Returns `false` if it did not exist.
    pub async fn purge(&self, character_id: i64) -> Result<bool> {
        let result = sqlx::query("delete from characters where id = $1")
            .bind(character_id)
            .execute(&self.db.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// The raw pool, for a query this API does not cover yet.
    pub fn pool(&self) -> &PgPool {
        &self.db.pool
    }
}

fn map_create_error(error: sqlx::Error, player_id: i64, slot: i16, name: &str) -> Error {
    if is_unique_violation(&error, "characters_name_key") {
        Error::CharacterNameTaken(name.to_string())
    } else if is_unique_violation(&error, "characters_player_slot_key") {
        Error::CharacterSlotTaken { player_id, slot }
    } else if is_foreign_key_violation(&error, "characters_player_id_fkey") {
        Error::PlayerNotFound(player_id)
    } else {
        error.into()
    }
}
