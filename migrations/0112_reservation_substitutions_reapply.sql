-- A MatchZy backup restore replaces MatchZy's rosters with the ones in the
-- backup, so substitutions made since are lost on the server. The restore
-- completes asynchronously (a map change or a warmup-queued restore runs it
-- again later), so the portal re-applies them on MatchZy's `backup_loaded`
-- event, or failing that on the next round end. This marks a reservation
-- whose substitutions still need re-applying after a restore.
ALTER TABLE server_reservations
    ADD COLUMN substitutions_reapply_since TIMESTAMPTZ;
