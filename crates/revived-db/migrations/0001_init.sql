-- ReVIved accounts, characters and hardware bindings (schema v1).
--
-- Design notes:
--  * bigint identity IDs are 8 bytes and sort well; they leave room for years of rows and keep
--    indexes (and the wire/API) compact.
--  * Every timestamp is timestamptz. Rust sees them as chrono::DateTime<Utc>; no local timezone is
--    ever stored, so two servers in different timezones agree.
--  * players.username is the canonical login key and is always lowercase. display_name keeps the
--    capitalisation the player typed. The unique index makes a login an index lookup, not a scan.
--  * Characters are soft-deleted: deleted_at keeps the row for audit, while the partial unique
--    indexes only cover live rows, so a deleted name or slot can be reused immediately.
--  * player_hwids is a history table. Rebinding revokes the old row instead of deleting it, and the
--    partial unique index permits exactly one *active* account per hardware id (anti-sharing).
--    Old rows stay queryable for support ("this PC used to belong to ...").

create table players (
    id            bigint generated always as identity primary key,
    username      text        not null,
    display_name  text        not null,
    -- NULL means the account is HWID-only. The API hashes passwords with Argon2id before they get
    -- here, so this column never contains plaintext.
    password_hash text,
    -- 0 = player, 1 = moderator, 2 = admin. Kept as smallint so adding a role later needs no rewrite.
    role          smallint    not null default 0,
    -- banned_until NULL together with banned = true means a permanent ban; a future timestamp means
    -- a temporary one. Keeping both lets an expired temporary ban stay visible in the row.
    banned        boolean     not null default false,
    banned_until  timestamptz,
    ban_reason    text,
    created_at    timestamptz not null default now(),
    last_seen_at  timestamptz not null default now(),
    constraint players_username_format check (
        username = lower(username)
        and char_length(username) between 3 and 24
        and username ~ '^[a-z0-9][a-z0-9_.-]*[a-z0-9]$'
    ),
    constraint players_display_name_len check (char_length(display_name) between 1 and 24),
    constraint players_role_range check (role between 0 and 2),
    constraint players_ban_reason_len check (ban_reason is null or char_length(ban_reason) <= 200)
);

comment on table players is 'One row per ReVIved account; holds role, ban state and last activity.';
comment on column players.username is 'Canonical lowercase login name; unique.';
comment on column players.display_name is 'Name shown in game; case and Unicode are preserved.';
comment on column players.password_hash is 'Argon2id PHC string, or NULL for HWID-only accounts.';
comment on column players.last_seen_at is 'Updated by the server at login and on a timer, not on every packet.';

create unique index players_username_key on players (username);

create table characters (
    id             bigint generated always as identity primary key,
    player_id      bigint      not null references players(id) on delete cascade,
    slot           smallint    not null,
    name           text        not null,
    -- Appearance is deliberately schemaless: the game's customisation data changes between builds,
    -- and the server only stores/returns it. The check keeps it a JSON object, not an array/scalar.
    appearance     jsonb       not null default '{}'::jsonb,
    created_at     timestamptz not null default now(),
    updated_at     timestamptz not null default now(),
    last_played_at timestamptz,
    deleted_at     timestamptz,
    constraint characters_slot_range check (slot between 1 and 8),
    constraint characters_name_len check (char_length(name) between 1 and 24),
    constraint characters_appearance_object check (jsonb_typeof(appearance) = 'object')
);

comment on table characters is 'Characters owned by a player; soft-deleted rows keep history.';
comment on column characters.slot is '1..=8, unique per player among live rows.';
comment on column characters.name is 'Display name, unique (case-insensitively) among live rows.';
comment on column characters.appearance is 'Opaque JSONB customisation blob owned by the client.';

-- One live character per slot and per name. Partial indexes let a soft-deleted character release
-- both its slot and its name without a background cleanup job.
create unique index characters_player_slot_key on characters (player_id, slot) where deleted_at is null;
create unique index characters_name_key on characters (lower(name)) where deleted_at is null;

-- updated_at is maintained by the database, so even a manual psql correction cannot leave it stale.
create function revived_touch_updated_at() returns trigger
language plpgsql
as $$
begin
    new.updated_at := now();
    return new;
end;
$$;

create trigger characters_touch_updated_at
before update on characters
for each row execute function revived_touch_updated_at();

create table player_hwids (
    player_id     bigint      not null references players(id) on delete cascade,
    -- HMAC-SHA-256(server pepper, client fingerprint): a database dump does not reveal a machine's
    -- raw identifiers, and a client cannot mint another player's stored key without the pepper.
    hwid          bytea       not null,
    label         text,
    first_seen_at timestamptz not null default now(),
    last_seen_at  timestamptz not null default now(),
    revoked_at    timestamptz,
    primary key (player_id, hwid),
    constraint player_hwids_len check (octet_length(hwid) = 32),
    constraint player_hwids_label_len check (label is null or char_length(label) <= 64)
);

comment on table player_hwids is 'Hardware ids bound to accounts; revoked rows are history.';
comment on column player_hwids.hwid is '32-byte HMAC of the client machine fingerprint.';
comment on column player_hwids.revoked_at is 'NULL = active binding; a timestamp = revoked, kept for audit.';

-- Anti-sharing: at most one account may be active on a given machine. Revoke the old binding first
-- to move a PC to another account (an admin action, see Players::bind_hwid).
create unique index player_hwids_active_key on player_hwids (hwid) where revoked_at is null;
