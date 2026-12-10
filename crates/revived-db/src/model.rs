//! Rows and input values shared by the repositories.
//!
//! Validation lives here, not in SQL alone: the database constraints are the last line of defence,
//! but the API reports a useful [`crate::Error::Invalid`] before a round trip. The limits match the
//! wire protocol's `MAX_NAME = 24`, so a value accepted here can always be sent to other players.

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{FromRow, Row};

use crate::error::{Error, Result};
use crate::hwid::HwidKey;

/// Shortest canonical username.
pub const MIN_USERNAME_LEN: usize = 3;
/// Longest canonical username (same as the protocol's `MAX_NAME`).
pub const MAX_USERNAME_LEN: usize = 24;
/// Longest display name (same as the protocol's `MAX_NAME`).
pub const MAX_DISPLAY_NAME_LEN: usize = 24;
/// Longest character name (same as the protocol's `MAX_NAME`).
pub const MAX_CHARACTER_NAME_LEN: usize = 24;
/// Highest character slot. Slots are 1-based and unique per player.
pub const MAX_CHARACTER_SLOTS: i16 = 8;
/// Longest free-form hardware label ("desktop", "laptop", ...).
pub const MAX_HWID_LABEL_LEN: usize = 64;
/// Largest page a list call will return; keeps an accidental `limit = i64::MAX` from exhausting RAM.
pub const MAX_PAGE_SIZE: i64 = 500;

/// Account permission level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Normal player.
    Player = 0,
    /// Can moderate players, not change the schema or roles.
    Moderator = 1,
    /// Full access, including bans and role changes.
    Admin = 2,
}

impl Role {
    /// Stored `smallint` value.
    pub fn as_i16(self) -> i16 {
        self as i16
    }

    /// Decode a stored value; unknown values fall back to [`Role::Player`] so a newer server's
    /// custom role cannot crash an older build that reads the row.
    pub fn from_i16(value: i16) -> Self {
        match value {
            1 => Self::Moderator,
            2 => Self::Admin,
            _ => Self::Player,
        }
    }
}

/// One account row (`players`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Player {
    /// Identity, stable for the account's lifetime.
    pub id: i64,
    /// Canonical lowercase login name.
    pub username: String,
    /// Name shown to other players.
    pub display_name: String,
    /// Permission level.
    pub role: Role,
    /// Whether a ban is recorded (expired temporary bans stay visible here).
    pub banned: bool,
    /// End of a temporary ban; `None` with `banned = true` is permanent.
    pub banned_until: Option<DateTime<Utc>>,
    /// Moderator-facing reason, never shown to the banned player by this module.
    pub ban_reason: Option<String>,
    /// Row creation time.
    pub created_at: DateTime<Utc>,
    /// Last time the server acknowledged this player (login, periodic touch).
    pub last_seen_at: DateTime<Utc>,
}

impl Player {
    /// Is the account banned right now? An expired temporary ban is not.
    pub fn is_banned(&self, now: DateTime<Utc>) -> bool {
        self.banned && self.banned_until.is_none_or(|until| until > now)
    }

    /// [`Player::is_banned`] at the current time, for callers that don't depend on chrono.
    pub fn is_banned_now(&self) -> bool {
        self.is_banned(Utc::now())
    }
}

impl<'r> FromRow<'r, PgRow> for Player {
    fn from_row(row: &'r PgRow) -> std::result::Result<Self, sqlx::Error> {
        let role: i16 = row.try_get("role")?;
        Ok(Self {
            id: row.try_get("id")?,
            username: row.try_get("username")?,
            display_name: row.try_get("display_name")?,
            role: Role::from_i16(role),
            banned: row.try_get("banned")?,
            banned_until: row.try_get("banned_until")?,
            ban_reason: row.try_get("ban_reason")?,
            created_at: row.try_get("created_at")?,
            last_seen_at: row.try_get("last_seen_at")?,
        })
    }
}

/// A new account, built before it exists.
///
/// ```
/// use revived_db::{HwidKey, NewPlayer, Role};
///
/// let account = NewPlayer::new("Choccy")
///     .display_name("ChoccyMilk")
///     .role(Role::Player)
///     .bind_hwid(HwidKey::from_bytes([1; 32]), Some("desktop"));
/// assert_eq!(account.username, "Choccy");
/// ```
#[derive(Clone)]
pub struct NewPlayer {
    /// Login name; trimmed, lowercased and validated by [`crate::Players::create`].
    pub username: String,
    /// Shown name; defaults to the trimmed username.
    pub display_name: Option<String>,
    /// Permission level.
    pub role: Role,
    /// Optional hardware binding created in the same transaction as the account.
    pub hwid: Option<(HwidKey, Option<String>)>,
    /// Optional plaintext password; hashed with Argon2id before it reaches the database.
    /// Redacted from `Debug`.
    pub password: Option<String>,
}

impl NewPlayer {
    /// Start an account with the given login name.
    pub fn new(username: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            display_name: None,
            role: Role::Player,
            hwid: None,
            password: None,
        }
    }

    /// Set the name other players see.
    pub fn display_name(mut self, name: impl Into<String>) -> Self {
        self.display_name = Some(name.into());
        self
    }

    /// Set the permission level (default [`Role::Player`]).
    pub fn role(mut self, role: Role) -> Self {
        self.role = role;
        self
    }

    /// Bind the account to a machine at creation time. The label is free-form.
    pub fn bind_hwid(mut self, hwid: HwidKey, label: Option<&str>) -> Self {
        self.hwid = Some((hwid, label.map(str::to_string)));
        self
    }

    /// Set a password (hashed by the API; never stored as plaintext).
    pub fn password(mut self, password: impl Into<String>) -> Self {
        self.password = Some(password.into());
        self
    }
}

impl fmt::Debug for NewPlayer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewPlayer")
            .field("username", &self.username)
            .field("display_name", &self.display_name)
            .field("role", &self.role)
            .field("hwid", &self.hwid)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .finish()
    }
}

/// One character row (`characters`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Character {
    /// Identity, stable while the row exists.
    pub id: i64,
    /// Owning account.
    pub player_id: i64,
    /// 1-based slot, unique per player among live characters.
    pub slot: i16,
    /// Display name, unique (case-insensitively) among live characters.
    pub name: String,
    /// Opaque customisation JSON object.
    pub appearance: Value,
    /// Row creation time.
    pub created_at: DateTime<Utc>,
    /// Last modification time, maintained by a database trigger.
    pub updated_at: DateTime<Utc>,
    /// Last time this character was selected, if ever.
    pub last_played_at: Option<DateTime<Utc>>,
    /// Soft-delete marker; `None` for a live character.
    pub deleted_at: Option<DateTime<Utc>>,
}

impl Character {
    /// Was this character soft-deleted?
    pub fn is_deleted(&self) -> bool {
        self.deleted_at.is_some()
    }
}

impl<'r> FromRow<'r, PgRow> for Character {
    fn from_row(row: &'r PgRow) -> std::result::Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            player_id: row.try_get("player_id")?,
            slot: row.try_get("slot")?,
            name: row.try_get("name")?,
            appearance: row.try_get("appearance")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
            last_played_at: row.try_get("last_played_at")?,
            deleted_at: row.try_get("deleted_at")?,
        })
    }
}

/// A new character, built before it exists.
#[derive(Debug, Clone)]
pub struct NewCharacter {
    /// Owning account.
    pub player_id: i64,
    /// 1-based slot (1..=[`MAX_CHARACTER_SLOTS`]).
    pub slot: i16,
    /// Display name; validated by [`crate::Characters::create`].
    pub name: String,
    /// Customisation JSON object; defaults to `{}`.
    pub appearance: Value,
}

impl NewCharacter {
    /// Start a character in `slot` with a name.
    pub fn new(player_id: i64, slot: i16, name: impl Into<String>) -> Self {
        Self {
            player_id,
            slot,
            name: name.into(),
            appearance: Value::Object(Default::default()),
        }
    }

    /// Replace the customisation blob (must be a JSON object).
    pub fn appearance(mut self, appearance: Value) -> Self {
        self.appearance = appearance;
        self
    }
}

/// One row of `player_hwids`: a binding, active or revoked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HwidBinding {
    /// Account the binding belongs to.
    pub player_id: i64,
    /// Peppered hardware id.
    pub hwid: HwidKey,
    /// Free-form label supplied when binding.
    pub label: Option<String>,
    /// When this machine was first seen on the account.
    pub first_seen_at: DateTime<Utc>,
    /// Last time the binding was used or verified.
    pub last_seen_at: DateTime<Utc>,
    /// `None` for the active binding; a timestamp for history rows.
    pub revoked_at: Option<DateTime<Utc>>,
}

impl HwidBinding {
    /// Is this the active binding?
    pub fn is_active(&self) -> bool {
        self.revoked_at.is_none()
    }
}

impl<'r> FromRow<'r, PgRow> for HwidBinding {
    fn from_row(row: &'r PgRow) -> std::result::Result<Self, sqlx::Error> {
        let raw: Vec<u8> = row.try_get("hwid")?;
        let hwid =
            HwidKey::from_slice(&raw).map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
        Ok(Self {
            player_id: row.try_get("player_id")?,
            hwid,
            label: row.try_get("label")?,
            first_seen_at: row.try_get("first_seen_at")?,
            last_seen_at: row.try_get("last_seen_at")?,
            revoked_at: row.try_get("revoked_at")?,
        })
    }
}

/// Trim and lowercase a login name, rejecting anything the schema would refuse.
pub(crate) fn normalize_username(raw: &str) -> Result<String> {
    let name = raw.trim();
    let length = name.chars().count();
    if !(MIN_USERNAME_LEN..=MAX_USERNAME_LEN).contains(&length) {
        return Err(Error::invalid(
            "username",
            format!("must be {MIN_USERNAME_LEN}..={MAX_USERNAME_LEN} characters, got {length}"),
        ));
    }
    if !name.is_ascii() {
        return Err(Error::invalid("username", "must be ASCII"));
    }
    let lower = name.to_ascii_lowercase();
    let first = lower.as_bytes()[0];
    let last = lower.as_bytes()[lower.len() - 1];
    if !first.is_ascii_alphanumeric() || !last.is_ascii_alphanumeric() {
        return Err(Error::invalid(
            "username",
            "must start and end with a letter or digit",
        ));
    }
    if !lower
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
    {
        return Err(Error::invalid(
            "username",
            "may contain only letters, digits, '_', '.' and '-'",
        ));
    }
    Ok(lower)
}

/// Trim a display/character name and reject control characters or an out-of-range length.
pub(crate) fn normalize_name(raw: &str, field: &'static str, max: usize) -> Result<String> {
    let name = raw.trim();
    let length = name.chars().count();
    if length == 0 || length > max {
        return Err(Error::invalid(
            field,
            format!("must be 1..={max} characters, got {length}"),
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(Error::invalid(field, "must not contain control characters"));
    }
    Ok(name.to_string())
}

/// Check and normalise the optional hardware label.
pub(crate) fn normalize_hwid_label(label: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = label else { return Ok(None) };
    let label = raw.trim();
    if label.is_empty() {
        return Ok(None);
    }
    let length = label.chars().count();
    if length > MAX_HWID_LABEL_LEN {
        return Err(Error::invalid(
            "hwid label",
            format!("must be at most {MAX_HWID_LABEL_LEN} characters, got {length}"),
        ));
    }
    if label.chars().any(char::is_control) {
        return Err(Error::invalid(
            "hwid label",
            "must not contain control characters",
        ));
    }
    Ok(Some(label.to_string()))
}

/// Check a 1-based character slot.
pub(crate) fn validate_slot(slot: i16) -> Result<i16> {
    if (1..=MAX_CHARACTER_SLOTS).contains(&slot) {
        Ok(slot)
    } else {
        Err(Error::invalid(
            "slot",
            format!("must be 1..={MAX_CHARACTER_SLOTS}, got {slot}"),
        ))
    }
}

/// Appearance must stay a JSON object so the schema check and the client agree.
pub(crate) fn validate_appearance(appearance: &Value) -> Result<()> {
    if appearance.is_object() {
        Ok(())
    } else {
        Err(Error::invalid("appearance", "must be a JSON object"))
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn at(seconds: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(seconds, 0).single().unwrap()
    }

    fn player(banned: bool, until: Option<DateTime<Utc>>) -> Player {
        Player {
            id: 1,
            username: "player".into(),
            display_name: "Player".into(),
            role: Role::Player,
            banned,
            banned_until: until,
            ban_reason: None,
            created_at: at(0),
            last_seen_at: at(0),
        }
    }

    #[test]
    fn permanent_and_temporary_bans() {
        assert!(player(true, None).is_banned(at(100)));
        assert!(player(true, Some(at(200))).is_banned(at(100)));
        assert!(
            !player(true, Some(at(100))).is_banned(at(100)),
            "a ban ends at its timestamp"
        );
        assert!(!player(false, Some(at(200))).is_banned(at(100)));
    }

    #[test]
    fn usernames_are_canonicalised() {
        assert_eq!(
            normalize_username("  Choccy.Milk-2  ").unwrap(),
            "choccy.milk-2"
        );
        assert_eq!(normalize_username("abc").unwrap(), "abc");
        assert_eq!(normalize_username("A_1").unwrap(), "a_1");
    }

    #[test]
    fn bad_usernames_are_rejected() {
        for name in ["", "ab", " a b ", "-abc", "abc-", "a b c", "юникод", "a/b"] {
            assert!(
                normalize_username(name).is_err(),
                "{name:?} should be rejected"
            );
        }
        assert!(normalize_username(&"a".repeat(MAX_USERNAME_LEN + 1)).is_err());
    }

    #[test]
    fn names_are_trimmed_and_checked() {
        assert_eq!(normalize_name("  Mike  ", "name", 24).unwrap(), "Mike");
        assert!(normalize_name("   ", "name", 24).is_err());
        assert!(normalize_name("a\nb", "name", 24).is_err());
        assert!(normalize_name(&"a".repeat(25), "name", 24).is_err());
    }

    #[test]
    fn slots_are_one_based() {
        assert_eq!(validate_slot(1).unwrap(), 1);
        assert_eq!(
            validate_slot(MAX_CHARACTER_SLOTS).unwrap(),
            MAX_CHARACTER_SLOTS
        );
        assert!(validate_slot(0).is_err());
        assert!(validate_slot(MAX_CHARACTER_SLOTS + 1).is_err());
    }

    #[test]
    fn appearance_must_be_an_object() {
        assert!(validate_appearance(&serde_json::json!({})).is_ok());
        assert!(validate_appearance(&serde_json::json!({"face": 1})).is_ok());
        assert!(validate_appearance(&serde_json::json!([])).is_err());
        assert!(validate_appearance(&serde_json::json!("x")).is_err());
    }

    #[test]
    fn roles_round_trip_and_unknown_values_are_safe() {
        for role in [Role::Player, Role::Moderator, Role::Admin] {
            assert_eq!(Role::from_i16(role.as_i16()), role);
        }
        assert_eq!(Role::from_i16(99), Role::Player);
    }

    #[test]
    fn new_player_debug_hides_the_password() {
        let account = NewPlayer::new("choccy").password("hunter2");
        let text = format!("{account:?}");
        assert!(!text.contains("hunter2"), "{text}");
        assert!(text.contains("***"), "{text}");
    }
}
