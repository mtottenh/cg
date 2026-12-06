-- Per-player rounds played (demo-stats schema_version 4+).
--
-- NULL = unknown: the row came from older stats JSON that only knew the map's
-- round count, so every player was credited with every round. 0 = the demo
-- shows the player in no live round (e.g. warmup only); such rows are kept for
-- visibility but are skipped when building demo-derived lineups.
ALTER TABLE demo_players ADD COLUMN rounds_played INTEGER;

COMMENT ON COLUMN demo_players.rounds_played IS
    'Live rounds this player took part in; NULL when the stats JSON predates per-player rounds (demo-stats schema_version < 4)';
