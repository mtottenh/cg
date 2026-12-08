-- One demo per map of a match.
--
-- A map's demo-derived lineup is replaced whole whenever a demo of that map
-- is (re)materialized, so two demos linked to the same (match, game_number)
-- would each erase the other's lineup rows. Unnumbered links (an auto-link
-- whose map could not be told) are exempt: their lineup rows are only ever
-- added to. Checked against production on 2026-12-08: no duplicates.
CREATE UNIQUE INDEX uq_demo_match_links_game
    ON demo_match_links (match_id, game_number)
    WHERE game_number IS NOT NULL;
