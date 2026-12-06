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
-- password_fix_attempts counts consecutive automatic re-applies since the
-- last match; it resets to 0 when the password matches again.
ALTER TABLE server_reservations
    ADD COLUMN password_checked_at TIMESTAMPTZ NULL,
    ADD COLUMN password_ok BOOLEAN NULL,
    ADD COLUMN password_mismatch_since TIMESTAMPTZ NULL,
    ADD COLUMN password_fix_attempts INTEGER NOT NULL DEFAULT 0,
    ADD COLUMN password_last_fix_at TIMESTAMPTZ NULL;

COMMENT ON COLUMN server_reservations.password_ok IS 'Whether the live sv_password matched connect_password at password_checked_at; NULL = unchecked/unsupported agent.';
COMMENT ON COLUMN server_reservations.password_fix_attempts IS 'Consecutive automatic set_password re-applies since the last verified match.';

-- Automatic re-applies are audited beside admin console commands, with no
-- admin to attribute: a NULL admin_user_id is the portal itself.
ALTER TABLE admin_server_commands
    ALTER COLUMN admin_user_id DROP NOT NULL;

COMMENT ON COLUMN admin_server_commands.admin_user_id IS 'The admin who sent the command; NULL when the portal sent it on its own (automatic sv_password re-apply).';
