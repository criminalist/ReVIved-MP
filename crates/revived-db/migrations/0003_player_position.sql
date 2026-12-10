-- B125: where a player stood when they last left a server, so the next join can put them back.
--
-- One place per account (not per character): the server has no character selection yet, and
-- the position belongs to the player's session, not to an appearance. Three columns instead
-- of an array keep them readable in psql and let the check below be a plain SQL expression.
-- All-or-none: a half-written place (x set, z missing) would put the player at altitude 0.

alter table players
    add column last_x double precision,
    add column last_y double precision,
    add column last_z double precision,
    add constraint players_position_all_or_none check (
        (last_x is null and last_y is null and last_z is null)
        or (last_x is not null and last_y is not null and last_z is not null)
    );

comment on column players.last_x is 'World X of the last saved position; NULL = none saved yet.';
comment on column players.last_y is 'World Y of the last saved position; NULL = none saved yet.';
comment on column players.last_z is 'World Z of the last saved position; NULL = none saved yet.';
