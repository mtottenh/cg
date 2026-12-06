-- Live sv_password verification (docs/server-console-design.md §5.6).
--
-- On 2026-12-05 a match's server dropped back to the box's default
-- sv_password after a map change, with nothing in any log saying so, and
-- players were refused with the password the site gave them. Agent 0.4.0
-- reports the SHA-256 of the live sv_password on every heartbeat; the portal
-- compares it with the reservation's connect password and records the verdict
-- here. Neither the live value nor its hash is stored: only whether it matched.
--
-- password_ok: NULL = never checked (or the agent cannot report it),
-- TRUE = the live value matched at password_checked_at, FALSE = it did not.
-- password_fix_attempts counts consecutive automatic re-applies; it resets to
-- 0 only once the password has matched on 3 heartbeats in a row
-- (password_match_streak), so a value that keeps reverting cannot earn a fresh
-- budget every minute. password_fix_total counts every automatic re-apply on
-- the reservation and is never reset: at 20 the portal stops for good.
-- A mismatch only becomes the verdict on its 2nd heartbeat in a row
-- (password_mismatch_streak), which rides out MatchZy applying its config;
-- readings more than 75 s apart do not count as in a row
-- (password_mismatch_seen_at). password_mismatch_armed_at is the first
-- reading of the current streak: the confirmed mismatch dates from it.
ALTER TABLE server_reservations
    ADD COLUMN password_checked_at TIMESTAMPTZ NULL,
    ADD COLUMN password_ok BOOLEAN NULL,
    ADD COLUMN password_mismatch_since TIMESTAMPTZ NULL,
    ADD COLUMN password_fix_attempts INTEGER NOT NULL DEFAULT 0,
    ADD COLUMN password_last_fix_at TIMESTAMPTZ NULL,
    ADD COLUMN password_match_streak INTEGER NOT NULL DEFAULT 0,
    ADD COLUMN password_mismatch_streak INTEGER NOT NULL DEFAULT 0,
    ADD COLUMN password_fix_total INTEGER NOT NULL DEFAULT 0,
    ADD COLUMN password_mismatch_armed_at TIMESTAMPTZ NULL,
    ADD COLUMN password_mismatch_seen_at TIMESTAMPTZ NULL;

COMMENT ON COLUMN server_reservations.password_ok IS 'Whether the live sv_password matched connect_password at password_checked_at; NULL = unchecked/unsupported agent.';
COMMENT ON COLUMN server_reservations.password_fix_attempts IS 'Consecutive automatic set_password re-applies; reset after 3 matching heartbeats in a row.';
COMMENT ON COLUMN server_reservations.password_match_streak IS 'Matching sv_password heartbeats in a row.';
COMMENT ON COLUMN server_reservations.password_mismatch_streak IS 'Mismatching sv_password heartbeats in a row (verdict confirmed at 2).';
COMMENT ON COLUMN server_reservations.password_fix_total IS 'Every automatic set_password re-apply on this reservation; never reset (hard cap 20).';

-- Automatic re-applies are audited beside admin console commands, with no
-- admin to attribute: a NULL admin_user_id is the portal itself.
ALTER TABLE admin_server_commands
    ALTER COLUMN admin_user_id DROP NOT NULL;

COMMENT ON COLUMN admin_server_commands.admin_user_id IS 'The admin who sent the command; NULL when the portal sent it on its own (automatic sv_password re-apply).';
