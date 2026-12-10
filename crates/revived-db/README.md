# revived-db

PostgreSQL storage for ReVIved. This is the **only** crate that knows SQL: the server (and later the
hub, tools and bot) call its typed API instead of opening their own connections. That keeps pooling,
migrations, password hashing and the hardware-id policy in one place.

The server is not wired to it yet; `crates/revived-db` is a complete, tested library so the next
step is only a dependency plus a few calls.

## Tables (schema v1)

### `players`

One row per account.

| column | type | notes |
| --- | --- | --- |
| `id` | `bigint identity` | stable account id |
| `username` | `text` | canonical **lowercase** login key, unique, 3..=24 chars |
| `display_name` | `text` | name shown in game, original case, 1..=24 chars |
| `password_hash` | `text NULL` | Argon2id PHC string; `NULL` = HWID-only account |
| `role` | `smallint` | 0 player, 1 moderator, 2 admin |
| `banned` | `bool` | a ban is recorded (an expired temporary ban stays visible) |
| `banned_until` | `timestamptz NULL` | `NULL` + `banned` = permanent |
| `ban_reason` | `text NULL` | moderator note |
| `created_at`, `last_seen_at` | `timestamptz` | UTC |

### `characters`

Up to **8** per player.

| column | type | notes |
| --- | --- | --- |
| `id` | `bigint identity` | stable character id |
| `player_id` | `bigint` | `ON DELETE CASCADE` |
| `slot` | `smallint` | 1..=8, unique per player among live rows |
| `name` | `text` | 1..=24 chars, unique case-insensitively among live rows |
| `appearance` | `jsonb` | must be an object; schema-free customisation blob |
| `created_at`, `updated_at` | `timestamptz` | `updated_at` maintained by a trigger |
| `last_played_at` | `timestamptz NULL` | set by `mark_played` |
| `deleted_at` | `timestamptz NULL` | soft delete; frees the slot and the name |

Partial unique indexes only cover `deleted_at IS NULL`, so reuse is immediate and no cleanup job is
needed.

### `player_hwids`

Binding history, not a single column: a rebind revokes the old row, which stays queryable for
support.

| column | type | notes |
| --- | --- | --- |
| `player_id` | `bigint` | `ON DELETE CASCADE` |
| `hwid` | `bytea` | exactly 32 bytes = HMAC-SHA-256(server pepper, client fingerprint) |
| `label` | `text NULL` | free-form ("desktop", "laptop") |
| `first_seen_at`, `last_seen_at` | `timestamptz` | |
| `revoked_at` | `timestamptz NULL` | `NULL` = active |

Policy:

* one **active** machine per account (`bind_hwid` revokes the previous one, in a transaction);
* one **active** account per machine (partial unique index) — this is the anti-sharing rule;
* moving a machine to another account is therefore an explicit revoke/bind (admin action);
* revoked rows are never deleted by the API.

## HWID flow

```text
client                                      server
------                                      ------
MachineGuid + system volume serial
        │ SHA-256 (Hwid::current)
        ▼
   32-byte Hwid  ────── Hello ─────────────►  pepper.key(hwid)  = HwidKey
                                              store in player_hwids
```

* `Hwid` is non-secret but personal; do not log it.
* `HwidPepper` is a 32-byte secret loaded from `REVIVED_HWID_PEPPER` (or a secret manager), never
  stored in PostgreSQL. Rotating it invalidates every binding.
* `HwidKey` is what the database stores. Its `Debug` output is `HwidKey(***)`.
* A hardware change (new disk, Windows reinstall) produces a new fingerprint; the account then needs
  an explicit rebind.

## API

Async (preferred for new code):

```rust
use revived_db::{Db, DbConfig, Hwid, HwidPepper, NewPlayer};

let cfg = DbConfig::from_env()?;                 // REVIVED_DATABASE_URL=postgres://...
let db = Db::open(&cfg).await?;                  // connect + migrations

let pepper = HwidPepper::from_env("REVIVED_HWID_PEPPER")?;
let machine = pepper.key(&Hwid::current()?);

let player = match db.players().find_by_hwid(&machine).await? {
    Some(player) => player,
    None => db.players()
        .create(NewPlayer::new("choccy").bind_hwid(machine, Some("desktop")))
        .await?,
};
db.players().touch(player.id).await?;
```

Blocking (for the current synchronous server):

```rust
use revived_db::{BlockingDb, DbConfig};

let db = BlockingDb::open(&DbConfig::from_env()?)?;
let player = db.players().find_by_username("choccy")?;
let characters = db.characters().list_for_player(player.unwrap().id)?;
db.shutdown()?;
```

Repositories:

* `db.players()` — `create`, `get`, `find_by_username`, `find_by_hwid`, `list`, `count`,
  `touch`, `touch_many`, `bind_hwid`, `active_hwid`, `hwid_bindings`, `verify_hwid`,
  `revoke_hwid`, `set_ban`, `clear_ban`, `set_role`, `set_password`, `clear_password`,
  `verify_password`, `delete`.
* `db.characters()` — `create`, `get`, `get_for_player`, `list_for_player`, `count_for_player`,
  `update_appearance`, `rename`, `move_slot`, `mark_played`, `delete` (soft), `purge` (hard).

All character mutations take both `player_id` and `character_id`, so a caller cannot edit another
player's character by guessing an id. `get_for_player` and the mutation methods use the same
`WHERE player_id = $2`, which also makes an IDOR attempt look like a 404.

Typed errors (`revived_db::Error`) distinguish conflicts:

```rust
match db.players().create(NewPlayer::new("choccy")).await {
    Err(revived_db::Error::UsernameTaken(name)) => { /* show "name taken" */ }
    other => { /* ... */ }
}
```

## Configuration

| env | default | meaning |
| --- | --- | --- |
| `REVIVED_DATABASE_URL` / `DATABASE_URL` | — | `postgres://user:pass@host:5432/db` |
| `REVIVED_DB_MAX_CONNECTIONS` | 16 | pool ceiling |
| `REVIVED_DB_MIN_CONNECTIONS` | 2 | eager connections |
| `REVIVED_DB_ACQUIRE_TIMEOUT_MS` | 5000 | wait for a free connection |
| `REVIVED_DB_IDLE_TIMEOUT_MS` | 600000 | `0` = never close idle |
| `REVIVED_DB_MAX_LIFETIME_MS` | 1800000 | `0` = never recycle |
| `REVIVED_DB_STATEMENT_CACHE` | 64 | prepared statements per connection |
| `REVIVED_DB_APPLICATION_NAME` | `revived` | shown in `pg_stat_activity` |
| `REVIVED_DB_AUTO_MIGRATE` | `true` | `Db::open` / `BlockingDb::open` migrate |
| `REVIVED_HWID_PEPPER` | — | 64 hex characters; required by the server, not by this crate |

`DbConfig`'s `Debug` redacts the password, so it is safe to log.

## Security

* Passwords are Argon2id PHC strings; plaintext never reaches PostgreSQL and the API never returns
  the hash.
* The HWID stored in `player_hwids` is `HMAC-SHA-256(pepper, client fingerprint)`. The pepper lives
  in the environment/secret manager, not in the database.
* `HwidPepper` and `HwidKey` print as `***` in `Debug`; do not add `Display`/`Serialize` for them.
* SQLx is built **without** a TLS feature, so the PostgreSQL link is plaintext. Keep the database on
  the same host or a private LAN; enable `tls-rustls` in `Cargo.toml` before using an untrusted
  network.

## Performance

* One bounded pool, shared by every repository and cheap to clone (`Db: Clone`).
* Every lookup has an index: canonical username, active HWID, active character names/slots.
* Prepared statements are cached per connection; the query set is small and fixed.
* `touch_many` updates a whole batch in one `WHERE id = ANY($1)` statement. Touch on login and on a
  timer, not per packet.
* `list` clamps `limit` to 500 so an accidental huge page cannot exhaust memory.
* Character creation, rebinding and account creation with a binding run in transactions.

## Migrations

`migrations/` is embedded with `sqlx::migrate!`. `Db::open` applies pending migrations by default;
`Db::connect` leaves the schema alone. sqlx records checksums in `_sqlx_migrations`, so editing an
applied migration is refused — add a new file instead (`0002_...sql`).

Migrations create:

* `players`, `characters`, `player_hwids`;
* `players_username_key`, `characters_player_slot_key`, `characters_name_key`,
  `player_hwids_active_key` (one account per machine), `player_hwids_active_player_key`
  (one active machine per account);
* the `characters_touch_updated_at` trigger.

## Testing

Unit tests run everywhere:

```text
cargo test -p revived-db
```

The PostgreSQL integration tests are `#[ignore]`d because they need a disposable database. Any local
cluster works; this example starts a temporary one on port 55432 (Windows paths shown):

```text
initdb -D %TEMP%\revived-pg -U postgres --auth=trust --encoding=UTF8 --no-locale
pg_ctl -D %TEMP%\revived-pg -o "-p 55432" -l %TEMP%\revived-pg\server.log start
createdb -p 55432 -U postgres revived_test

set REVIVED_DB_TEST_URL=postgres://postgres@127.0.0.1:55432/revived_test
cargo test -p revived-db --test postgres -- --ignored
```

The tests create unique usernames/names per run and clean up after themselves; they never touch a
non-test database. Stop the cluster with `pg_ctl -D %TEMP%\revived-pg stop`.

## Wiring it into the server later

1. Add `revived-db = { path = "../crates/revived-db" }` to `server/Cargo.toml`.
2. In `main.rs`, build a `BlockingDb` once (or an async `Db` if the server grows a runtime) and keep
   it next to `Server`. Do not open a connection per packet.
3. At startup: `db.health()` and, if not using `open`, `db.migrate()`.
4. At login: `pepper.key(&hwid)` → `find_by_hwid` → `is_banned` → `touch`.
5. After selecting a character: `characters.get_for_player` and `mark_played`.
6. On disconnect: optionally `touch` once more; do not delete the account.
