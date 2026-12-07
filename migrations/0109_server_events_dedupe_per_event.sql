-- Stop dropping distinct MatchZy events that share a (map, round) slot.
--
-- 0082 de-duplicated every event on (reservation, type, map, round). That is
-- right for the lifecycle events, which happen once per slot and whose
-- replays must be no-ops, but MatchZy sends many player_death events per
-- round, and player_disconnect / player_connect / game_paused /
-- game_unpaused carry no round (and some no map). Only the first of each was
-- kept: one kill per round, one disconnect per match, one pause per map.
--
-- Lifecycle and per-round singleton events keep the old key. Every other
-- event type adds an md5 of its payload. MatchZy payloads carry no timestamp,
-- so a genuine replay is byte-identical (jsonb::text is canonical) and still
-- de-duplicates, while distinct events with different payloads are kept.
--
-- Only the lifecycle types are processed (game_server_flow::process_event);
-- a new type added there that must happen once per slot belongs in the list.

DROP INDEX IF EXISTS uq_server_events_dedupe;

CREATE UNIQUE INDEX uq_server_events_dedupe ON server_events (
    reservation_id,
    event_type,
    COALESCE(map_number, -1),
    COALESCE(round_number, -1),
    (CASE
        WHEN event_type IN (
            'series_start', 'going_live', 'round_start', 'round_end',
            'map_result', 'series_end', 'backup_uploaded'
        ) THEN ''
        ELSE md5(payload::text)
    END)
);
