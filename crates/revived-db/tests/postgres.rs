//! Integration tests against a disposable PostgreSQL database.
//!
//! They are ignored by default so `cargo test` works on a machine without PostgreSQL. Run them
//! against a scratch database (never a real one) with:
//!
//! ```text
//! REVIVED_DB_TEST_URL=postgres://postgres@127.0.0.1:55432/revived_test \
//!     cargo test -p revived-db --test postgres -- --ignored
//! ```
//!
//! On PowerShell:
//!
//! ```text
//! $env:REVIVED_DB_TEST_URL = "postgres://postgres@127.0.0.1:55432/revived_test"
//! cargo test -p revived-db --test postgres -- --ignored
//! ```

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{Duration, Utc};
use revived_db::{
    BlockingDb, Db, DbConfig, Error, Hwid, HwidKey, HwidPepper, NewCharacter, NewPlayer, Role,
};
use serde_json::json;

fn test_url() -> String {
    std::env::var("REVIVED_DB_TEST_URL")
        .expect("set REVIVED_DB_TEST_URL to a disposable postgres:// database")
}

async fn test_db() -> Db {
    let mut cfg = DbConfig::new(test_url());
    cfg.max_connections = 8;
    cfg.min_connections = 0;
    Db::open(&cfg).await.expect("connect and migrate")
}

/// A value short enough for a username (24 chars) but unique across parallel tests and reruns.
fn unique(prefix: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.subsec_nanos())
        .unwrap_or(0);
    format!(
        "{prefix}{}{}{}",
        std::process::id() % 100_000,
        NEXT.fetch_add(1, Ordering::Relaxed),
        nanos % 10_000
    )
}

fn key(seed: &str) -> HwidKey {
    HwidPepper::from_bytes([0x5a; 32]).key(&Hwid::from_parts(&[("test", seed.as_bytes())]))
}

#[tokio::test]
#[ignore = "requires REVIVED_DB_TEST_URL"]
async fn accounts_and_hwid_bindings() {
    let db = test_db().await;
    let u1 = unique("a");
    let u2 = unique("b");
    let u3 = unique("c");
    let k1 = key(&u1);
    let k2 = key(&u2);
    let k3 = key(&u3);

    let p1 = db
        .players()
        .create(
            NewPlayer::new(u1.as_str())
                .display_name("Alpha")
                .bind_hwid(k1, Some("desktop")),
        )
        .await
        .unwrap();
    assert_eq!(p1.username, u1);
    assert_eq!(p1.display_name, "Alpha");
    assert_eq!(p1.role, Role::Player);
    assert!(!p1.banned);

    // The canonical username is lowercase, but a login can be typed in any case.
    let found = db
        .players()
        .find_by_username(&u1.to_uppercase())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.id, p1.id);
    assert_eq!(
        db.players().find_by_hwid(&k1).await.unwrap().unwrap().id,
        p1.id
    );
    assert!(db.players().verify_hwid(p1.id, &k1).await.unwrap());
    assert!(!db.players().verify_hwid(p1.id, &k2).await.unwrap());

    let p2 = db
        .players()
        .create(NewPlayer::new(u2.as_str()).bind_hwid(k2, None))
        .await
        .unwrap();

    // One active account per machine.
    assert!(matches!(
        db.players()
            .create(NewPlayer::new(u3.as_str()).bind_hwid(k1, None))
            .await,
        Err(Error::HwidAlreadyBound)
    ));
    assert!(
        db.players().find_by_username(&u3).await.unwrap().is_none(),
        "a failed hardware binding must roll the account insert back"
    );
    assert!(matches!(
        db.players().bind_hwid(p2.id, &k1, None).await,
        Err(Error::HwidAlreadyBound)
    ));
    assert!(matches!(
        db.players().create(NewPlayer::new(u1.as_str())).await,
        Err(Error::UsernameTaken(_))
    ));

    // Rebinding revokes the old key and keeps it as history.
    db.players()
        .bind_hwid(p1.id, &k3, Some("new PC"))
        .await
        .unwrap();
    let active = db.players().active_hwid(p1.id).await.unwrap().unwrap();
    assert_eq!(active.hwid, k3);
    assert_eq!(active.label.as_deref(), Some("new PC"));
    assert!(!db.players().verify_hwid(p1.id, &k1).await.unwrap());
    assert_eq!(
        db.players().find_by_hwid(&k3).await.unwrap().unwrap().id,
        p1.id
    );
    assert!(db.players().find_by_hwid(&k1).await.unwrap().is_none());
    let history = db.players().hwid_bindings(p1.id).await.unwrap();
    assert_eq!(history.len(), 2);
    assert!(history
        .iter()
        .any(|binding| binding.hwid == k1 && !binding.is_active()));
    assert!(db.players().revoke_hwid(p1.id, &k3).await.unwrap());
    assert!(!db.players().revoke_hwid(p1.id, &k3).await.unwrap());
    assert!(db.players().active_hwid(p1.id).await.unwrap().is_none());

    // Validation happens before SQL.
    assert!(matches!(
        db.players().create(NewPlayer::new("ab")).await,
        Err(Error::Invalid { .. })
    ));
    assert!(matches!(
        db.players()
            .create(NewPlayer::new(u3.as_str()).display_name("bad\nname"))
            .await,
        Err(Error::Invalid { .. })
    ));

    assert!(db.players().delete(p1.id).await.unwrap());
    assert!(db.players().delete(p2.id).await.unwrap());
    assert!(db.players().get(p1.id).await.unwrap().is_none());
}

#[tokio::test]
#[ignore = "requires REVIVED_DB_TEST_URL"]
async fn characters_are_scoped_and_recyclable() {
    let db = test_db().await;
    let u1 = unique("p");
    let u2 = unique("q");
    let p1 = db
        .players()
        .create(NewPlayer::new(u1.as_str()))
        .await
        .unwrap();
    let p2 = db
        .players()
        .create(NewPlayer::new(u2.as_str()))
        .await
        .unwrap();

    let name1 = format!("Mike{}", &u1[1..]);
    let name2 = format!("Frank{}", &u1[1..]);
    let c1 = db
        .characters()
        .create(NewCharacter::new(p1.id, 1, name1.as_str()).appearance(json!({"face": 3})))
        .await
        .unwrap();
    assert_eq!(c1.slot, 1);
    assert_eq!(c1.appearance["face"], 3);

    let c2 = db
        .characters()
        .create(NewCharacter::new(p1.id, 2, name2.as_str()))
        .await
        .unwrap();
    assert_eq!(db.characters().count_for_player(p1.id).await.unwrap(), 2);
    assert_eq!(
        db.characters().list_for_player(p1.id).await.unwrap().len(),
        2
    );
    assert_eq!(
        db.characters().get_for_player(p2.id, c1.id).await.unwrap(),
        None
    );
    assert_eq!(
        db.characters()
            .get_for_player(p1.id, c1.id)
            .await
            .unwrap()
            .unwrap()
            .id,
        c1.id
    );

    // Names are globally unique among live characters, case-insensitively.
    assert!(matches!(
        db.characters()
            .create(NewCharacter::new(p2.id, 1, name1.to_lowercase().as_str()))
            .await,
        Err(Error::CharacterNameTaken(_))
    ));
    // Slots are unique per player.
    assert!(matches!(
        db.characters()
            .create(NewCharacter::new(p1.id, 2, "Other"))
            .await,
        Err(Error::CharacterSlotTaken { .. })
    ));
    // Range and JSON shape are checked before SQL.
    assert!(matches!(
        db.characters()
            .create(NewCharacter::new(p1.id, 9, "Nine"))
            .await,
        Err(Error::Invalid { .. })
    ));
    assert!(matches!(
        db.characters()
            .create(NewCharacter::new(p1.id, 3, "Array").appearance(json!([])))
            .await,
        Err(Error::Invalid { .. })
    ));
    // A character cannot be attached to a player that does not exist (FK violation).
    let ghost = unique("ghost");
    assert!(matches!(
        db.characters()
            .create(NewCharacter::new(i64::MAX, 1, ghost.as_str()))
            .await,
        Err(Error::PlayerNotFound(_))
    ));

    let updated = db
        .characters()
        .update_appearance(p1.id, c1.id, &json!({"face": 9}))
        .await
        .unwrap();
    assert_eq!(updated.appearance["face"], 9);
    assert!(matches!(
        db.characters()
            .update_appearance(p2.id, c1.id, &json!({}))
            .await,
        Err(Error::CharacterNotFound(_))
    ));

    let renamed = format!("Michael{}", &u1[1..]);
    let renamed_row = db
        .characters()
        .rename(p1.id, c1.id, &renamed)
        .await
        .unwrap();
    assert_eq!(renamed_row.name, renamed);
    let moved = db.characters().move_slot(p1.id, c1.id, 3).await.unwrap();
    assert_eq!(moved.slot, 3);
    assert!(db.characters().mark_played(c1.id).await.unwrap());
    assert!(db
        .characters()
        .get(c1.id)
        .await
        .unwrap()
        .unwrap()
        .last_played_at
        .is_some());

    // Soft delete frees both the name and the slot.
    assert!(db.characters().delete(p1.id, c1.id).await.unwrap());
    assert!(!db.characters().delete(p1.id, c1.id).await.unwrap());
    assert!(db.characters().get(c1.id).await.unwrap().is_none());
    let reused = db
        .characters()
        .create(NewCharacter::new(p1.id, 3, renamed.as_str()))
        .await
        .unwrap();
    assert_eq!(reused.name, renamed);

    // Ownership is enforced for mutations.
    assert!(!db.characters().delete(p2.id, c2.id).await.unwrap());
    assert!(db.characters().delete(p1.id, c2.id).await.unwrap());
    assert!(db.characters().purge(reused.id).await.unwrap());

    db.players().delete(p1.id).await.unwrap();
    db.players().delete(p2.id).await.unwrap();
}

#[tokio::test]
#[ignore = "requires REVIVED_DB_TEST_URL"]
async fn ban_role_touch_and_password() {
    let db = test_db().await;
    let username = unique("r");
    let player = db
        .players()
        .create(NewPlayer::new(username.as_str()).password("correct horse"))
        .await
        .unwrap();

    assert!(db
        .players()
        .verify_password(player.id, "correct horse")
        .await
        .unwrap());
    assert!(!db
        .players()
        .verify_password(player.id, "wrong password")
        .await
        .unwrap());
    db.players()
        .set_password(player.id, "another good one")
        .await
        .unwrap();
    assert!(db
        .players()
        .verify_password(player.id, "another good one")
        .await
        .unwrap());
    db.players().clear_password(player.id).await.unwrap();
    assert!(!db
        .players()
        .verify_password(player.id, "another good one")
        .await
        .unwrap());

    let until = Utc::now() + Duration::hours(1);
    db.players()
        .set_ban(player.id, Some(until), Some("test ban"))
        .await
        .unwrap();
    let banned = db.players().get(player.id).await.unwrap().unwrap();
    assert!(banned.banned);
    assert!(banned.is_banned(Utc::now()));
    assert_eq!(banned.ban_reason.as_deref(), Some("test ban"));
    db.players().clear_ban(player.id).await.unwrap();
    assert!(!db
        .players()
        .get(player.id)
        .await
        .unwrap()
        .unwrap()
        .is_banned(Utc::now()));

    db.players().set_role(player.id, Role::Admin).await.unwrap();
    assert_eq!(
        db.players().get(player.id).await.unwrap().unwrap().role,
        Role::Admin
    );

    assert_eq!(
        db.players()
            .touch_many(&[player.id, i64::MAX])
            .await
            .unwrap(),
        1
    );
    assert_eq!(db.players().touch_many(&[]).await.unwrap(), 0);
    assert!(db.players().touch(player.id).await.unwrap());
    assert!(!db.players().touch(i64::MAX).await.unwrap());
    assert!(db
        .players()
        .list(10, 0)
        .await
        .unwrap()
        .iter()
        .any(|row| row.id == player.id));
    assert!(db.players().count().await.unwrap() >= 1);

    assert!(db.players().delete(player.id).await.unwrap());
}

#[tokio::test]
#[ignore = "requires REVIVED_DB_TEST_URL"]
async fn position_is_saved_loaded_and_checked() {
    let db = test_db().await;
    let username = unique("s");
    let player = db
        .players()
        .create(NewPlayer::new(username.as_str()))
        .await
        .unwrap();

    // Nothing saved yet.
    assert_eq!(db.players().position(player.id).await.unwrap(), None);

    db.players()
        .save_position(player.id, [-1234.5, 678.25, 31.0])
        .await
        .unwrap();
    assert_eq!(
        db.players().position(player.id).await.unwrap(),
        Some([-1234.5, 678.25, 31.0])
    );
    // Saving again replaces the place.
    db.players()
        .save_position(player.id, [1.0, 2.0, 3.0])
        .await
        .unwrap();
    assert_eq!(
        db.players().position(player.id).await.unwrap(),
        Some([1.0, 2.0, 3.0])
    );

    // A non-finite coordinate is refused before SQL.
    assert!(matches!(
        db.players()
            .save_position(player.id, [f64::NAN, 0.0, 0.0])
            .await,
        Err(Error::Invalid { .. })
    ));
    assert_eq!(
        db.players().position(player.id).await.unwrap(),
        Some([1.0, 2.0, 3.0]),
        "the refused save changed nothing"
    );
    // An unknown account is an error, not a silent no-op.
    assert!(matches!(
        db.players().save_position(i64::MAX, [0.0; 3]).await,
        Err(Error::PlayerNotFound(_))
    ));
    assert!(matches!(
        db.players().position(i64::MAX).await,
        Err(Error::PlayerNotFound(_))
    ));

    db.players().delete(player.id).await.unwrap();
}

#[test]
#[ignore = "requires REVIVED_DB_TEST_URL"]
fn blocking_facade_mirrors_async() {
    let mut cfg = DbConfig::new(test_url());
    cfg.min_connections = 0;
    let db = BlockingDb::open(&cfg).unwrap();
    db.health().unwrap();

    let username = unique("z");
    let player = db
        .players()
        .create(NewPlayer::new(username.as_str()))
        .unwrap();
    assert_eq!(
        db.players().get(player.id).unwrap().unwrap().username,
        username
    );
    db.players()
        .save_position(player.id, [4.0, 5.0, 6.0])
        .unwrap();
    assert_eq!(
        db.players().position(player.id).unwrap(),
        Some([4.0, 5.0, 6.0])
    );
    assert!(db.players().delete(player.id).unwrap());
    db.shutdown().unwrap();
}
