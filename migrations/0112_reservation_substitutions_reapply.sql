-- A MatchZy backup restore replaces MatchZy's rosters with the ones in the
-- backup, so substitutions made since are lost on the server. MatchZy
-- finishes a restore asynchronously (after a map change, or once a
-- warmup-queued restore goes live) and then sends `backup_loaded`; the
-- portal re-applies the substitutions then, from the difference between the
-- restored backup's rosters and the match's effective lineups.
--
-- substitutions_reapply_since       restore requested, re-apply outstanding
-- substitutions_reapply_backup_key  storage key of the backup restored
-- substitutions_reapply_loaded_at   MatchZy reported the restore loaded
-- substitutions_reapply_claimed_at  a re-apply is in flight (lease)
-- substitutions_reapply_note        latest outcome, for the admin views
-- substitutions_reapply_gave_up_at  the re-apply was abandoned
ALTER TABLE server_reservations
    ADD COLUMN substitutions_reapply_since TIMESTAMPTZ,
    ADD COLUMN substitutions_reapply_backup_key TEXT,
    ADD COLUMN substitutions_reapply_loaded_at TIMESTAMPTZ,
    ADD COLUMN substitutions_reapply_claimed_at TIMESTAMPTZ,
    ADD COLUMN substitutions_reapply_note TEXT,
    ADD COLUMN substitutions_reapply_gave_up_at TIMESTAMPTZ;
