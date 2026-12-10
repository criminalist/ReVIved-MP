-- Enforce at the database level what Players::bind_hwid already does in a transaction: an account
-- has at most one active machine. The API revokes the previous row before inserting the new one;
-- this partial index catches manual SQL, restores and future code paths that forget that step.
create unique index player_hwids_active_player_key
    on player_hwids (player_id)
    where revoked_at is null;
