-- Migration: profile win/loss records derived from the per-match ledger
--
-- `player_match_stats_applied` (0073) only proved that a match had been
-- counted for a player; the counters themselves were bumped once at
-- completion and never corrected. A lineup built after completion (a demo
-- parsed late), a player the lineup moved to the other side, or a changed
-- winner left the profile wrong for good.
--
-- The ledger now records what each player is credited with — the outcome,
-- the registration they played for, and when the match completed — and
-- `player_game_profiles.matches_played / wins / losses / draws / win_streak
-- / best_win_streak / first_match_at / last_match_at` are derived from it
-- (streaks in completion order). Reconciling a match rewrites its rows from
-- its current lineups and result; it does not touch game_specific_stats.
-- Rows are never deleted by reconciliation, only voided (voided_at) and
-- revived.

ALTER TABLE player_match_stats_applied
    ADD COLUMN outcome VARCHAR(8),
    ADD COLUMN registration_id UUID REFERENCES tournament_registrations(id) ON DELETE SET NULL,
    ADD COLUMN match_completed_at TIMESTAMPTZ,
    -- When the match's cumulative game_specific_stats were applied to the
    -- profile (once per player and match; not re-derived).
    ADD COLUMN game_stats_applied_at TIMESTAMPTZ,
    -- Set while the match no longer credits the player (result reset or
    -- replayed, player left the lineup): the row stops counting but is kept,
    -- so its game_stats_applied_at survives and a replay is not applied twice.
    ADD COLUMN voided_at TIMESTAMPTZ,
    ADD CONSTRAINT player_match_stats_applied_check_outcome
        CHECK (outcome IS NULL OR outcome IN ('win', 'loss', 'draw'));

COMMENT ON COLUMN player_match_stats_applied.outcome IS
    'win | loss | draw for this player; NULL only on a pre-0113 row the backfill could not place';
COMMENT ON COLUMN player_match_stats_applied.registration_id IS
    'The registration the player is credited for';
COMMENT ON COLUMN player_match_stats_applied.match_completed_at IS
    'The match''s completion time: orders the player''s streak';

-- Every existing row was written with its game_specific_stats applied.
UPDATE player_match_stats_applied SET game_stats_applied_at = applied_at;

-- Backfill from current data, by the completion's own rule: the player's
-- registration is the one whose credited lineup (its single most
-- authoritative source: demo, admin, evidence, declared) holds them, or
-- whose own player they are when it has no lineup. A player on both sides
-- or neither stays NULL until the match is reconciled.
WITH ranked AS (
    SELECT ml.match_id, ml.registration_id, mlp.player_id, mlp.source,
           MIN(CASE mlp.source WHEN 'demo' THEN 1 WHEN 'admin' THEN 2
                               WHEN 'evidence' THEN 3 WHEN 'declared' THEN 4 ELSE 5 END)
               OVER (PARTITION BY ml.match_id, ml.registration_id) AS best,
           CASE mlp.source WHEN 'demo' THEN 1 WHEN 'admin' THEN 2
                           WHEN 'evidence' THEN 3 WHEN 'declared' THEN 4 ELSE 5 END AS rank
    FROM match_lineup_players mlp
    JOIN match_lineups ml ON ml.id = mlp.lineup_id
),
credited AS (
    SELECT DISTINCT match_id, registration_id, player_id FROM ranked WHERE rank = best
    UNION
    SELECT m.id, r.id, r.player_id
    FROM tournament_matches m
    JOIN tournament_registrations r
      ON r.id IN (m.participant1_registration_id, m.participant2_registration_id)
    WHERE r.player_id IS NOT NULL
      AND NOT EXISTS (SELECT 1 FROM match_lineups ml
                      JOIN match_lineup_players mlp ON mlp.lineup_id = ml.id
                      WHERE ml.match_id = m.id AND ml.registration_id = r.id)
),
placed AS (
    SELECT a.id, MIN(c.registration_id::text)::uuid AS registration_id
    FROM player_match_stats_applied a
    JOIN credited c ON c.match_id = a.match_id AND c.player_id = a.player_id
    GROUP BY a.id
    HAVING COUNT(DISTINCT c.registration_id) = 1
)
UPDATE player_match_stats_applied a
SET registration_id = p.registration_id,
    outcome = CASE
        WHEN m.winner_registration_id = p.registration_id THEN 'win'
        WHEN m.loser_registration_id = p.registration_id THEN 'loss'
    END
FROM placed p, tournament_matches m
WHERE p.id = a.id AND m.id = a.match_id;

UPDATE player_match_stats_applied a
SET match_completed_at = m.completed_at
FROM tournament_matches m
WHERE m.id = a.match_id;
