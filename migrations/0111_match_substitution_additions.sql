-- Match substitutions become additions (docs/match-substitutions-investigation.md).
--
-- A substitution used to be a one-for-one swap from the team-season roster,
-- which could never bring anyone new in. It now has a kind:
--   add    : a player joins the side for this match; nobody leaves (default)
--   swap   : a player joins and another leaves (removal waits for a round end)
--   short  : a player leaves and the side plays one short
--   remove : a player leaves without changing the ready count
-- and a source (captain, admin, or a raw console command the portal saw).

ALTER TABLE match_substitutions
    ALTER COLUMN player_out_id DROP NOT NULL,
    ADD COLUMN kind VARCHAR(10) NOT NULL DEFAULT 'swap',
    ADD COLUMN source VARCHAR(10) NOT NULL DEFAULT 'captain',
    -- Admin note (why an admin added or removed the player).
    ADD COLUMN reason TEXT,
    -- Rule warnings shown when the request was made (majority rule).
    ADD COLUMN warnings JSONB NOT NULL DEFAULT '[]'::jsonb,
    -- Failed attempts to apply on the server; bounded, then `failed`.
    ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0,
    -- When the incoming player was added on the server (a swap stays
    -- `applying` until the removal half runs at a round end).
    ADD COLUMN in_applied_at TIMESTAMPTZ;

UPDATE match_substitutions SET kind = 'short' WHERE player_in_id IS NULL;
UPDATE match_substitutions SET in_applied_at = applied_at
    WHERE player_in_id IS NOT NULL AND applied_at IS NOT NULL;

ALTER TABLE match_substitutions
    ALTER COLUMN kind DROP DEFAULT,
    ADD CONSTRAINT match_substitutions_check_kind
        CHECK (kind IN ('add', 'swap', 'short', 'remove')),
    ADD CONSTRAINT match_substitutions_check_source
        CHECK (source IN ('captain', 'admin', 'console')),
    ADD CONSTRAINT match_substitutions_check_kind_players CHECK (
        (kind = 'add' AND player_out_id IS NULL AND player_in_id IS NOT NULL)
        OR (kind = 'swap' AND player_out_id IS NOT NULL AND player_in_id IS NOT NULL)
        OR (kind IN ('short', 'remove') AND player_out_id IS NOT NULL AND player_in_id IS NULL)
    );

-- One in-flight request per outgoing player, and now also per incoming one.
DROP INDEX uq_match_substitutions_live;
CREATE UNIQUE INDEX uq_match_substitutions_live ON match_substitutions(match_id, player_out_id)
    WHERE status IN ('pending', 'awaiting_approval', 'applying') AND player_out_id IS NOT NULL;
CREATE UNIQUE INDEX uq_match_substitutions_live_in ON match_substitutions(match_id, player_in_id)
    WHERE status IN ('pending', 'awaiting_approval', 'applying') AND player_in_id IS NOT NULL;
