//! Live `sv_password` verification and re-apply
//! (docs/server-console-design.md §5.6).
//!
//! Every agent 0.4.0+ heartbeat carries the SHA-256 of the live
//! `sv_password`. While a reservation is `configuring`/`ready`/`live` on the
//! server, the portal compares it with the reservation's connect password
//! and records the verdict on the reservation. On a mismatch it re-applies
//! the password through the agent's `set_password` — at most once every
//! [`PASSWORD_FIX_MIN_INTERVAL_SECS`], at most [`PASSWORD_FIX_MAX_ATTEMPTS`]
//! times in a row — and then leaves the mismatch flagged for an admin, who
//! has the same re-apply as a break-glass button in the console.
//!
//! The password, the reported hash and the expected hash are never logged,
//! stored or returned: only the verdict is. Every re-apply is audited in
//! `admin_server_commands` as `sv_password ****`.

use crate::websocket::agent_manager::{AgentCommand, AgentConnectionManager, Reported};
use chrono::{Duration, Utc};
use portal_core::ids::{GameServerId, UserId};
use portal_domain::entities::ServerReservation;
use portal_domain::repositories::{
    AdminServerCommandRepository, CreateAdminServerCommand, ServerReservationRepository,
};
use portal_domain::services::game_server::{
    PASSWORD_FIX_MAX_ATTEMPTS, PASSWORD_FIX_MIN_INTERVAL_SECS, password_checkable,
    password_fingerprint_matches, settable_password,
};
use portal_plugins::games::cs2::console;
use std::sync::Arc;

/// The audit row's `kind` for a password re-apply.
pub const SET_PASSWORD_KIND: &str = "set_password";
/// The audit row's `command`: what was sent, the secret masked.
pub const SET_PASSWORD_AUDITED: &str = "sv_password ****";
/// What the audit row keeps of an output.
const AUDIT_OUTPUT_MAX: usize = 4 * 1024;

/// `PORTAL_GAMESERVER_PASSWORD_ENFORCE`: whether a mismatch is re-applied
/// automatically. Default on; `false`/`0`/`no` turns it off (the check and
/// the admin re-apply still run).
#[must_use]
pub fn enforce_from_env() -> bool {
    std::env::var("PORTAL_GAMESERVER_PASSWORD_ENFORCE")
        .map_or(true, |v| !matches!(v.trim(), "false" | "0" | "no"))
}

/// How a re-apply went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReapplyOutcome {
    /// Whether the agent ran it.
    pub applied: bool,
    /// The agent's read-back: `Some(true)` the live value now matches,
    /// `None` the read-back was unparseable (or nothing was applied).
    pub verified: Option<bool>,
    /// Why it was not applied, the secret masked.
    pub error: Option<String>,
    /// The agent does not know `set_password` (older than 0.4.0).
    pub unsupported: bool,
}

/// Password verification for game-server reservations.
#[derive(Clone)]
pub struct PasswordChecker {
    /// Re-apply automatically on a mismatch.
    pub enforce: bool,
    pub reservations: Arc<portal_db::PgServerReservationRepository>,
    pub audit: Arc<portal_db::PgAdminServerCommandRepository>,
    pub agent_manager: Arc<AgentConnectionManager>,
}

/// Replace every occurrence of `secret` in `text`.
fn mask(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        text.to_string()
    } else {
        text.replace(secret, "****")
    }
}

impl PasswordChecker {
    /// Judge one heartbeat's `sv_password_sha256` against the reservation
    /// holding the server, record the verdict, and start an automatic
    /// re-apply when one is due. Never waits for the agent: the re-apply
    /// runs in its own task.
    pub async fn on_heartbeat(
        &self,
        server_id: GameServerId,
        server_name: &str,
        reservation: Option<&ServerReservation>,
        reported: &Reported<String>,
    ) {
        let Some(r) = reservation.filter(|r| password_checkable(r.status)) else {
            return;
        };
        let prior = r.password_check;
        let now = Utc::now();
        match reported {
            // An agent that cannot report: forget any verdict it can no
            // longer refresh. No re-apply — it would not know the verb.
            Reported::Absent => {
                if prior.ok.is_some()
                    && let Err(e) = self.reservations.clear_password_check(r.id).await
                {
                    tracing::warn!(reservation_id = %r.id, error = %e,
                        "password check not cleared");
                }
            }
            // RCON failed or the echo did not parse: no verdict either way;
            // the last one stands with its timestamp.
            Reported::Unknown => {}
            Reported::Value(hash) => {
                if password_fingerprint_matches(hash, &r.connect_password) {
                    if let Err(e) = self.reservations.record_password_match(r.id, now).await {
                        tracing::warn!(reservation_id = %r.id, error = %e,
                            "password check not recorded");
                        return;
                    }
                    if prior.ok == Some(false) {
                        tracing::info!(
                            reservation_id = %r.id, server_id = %server_id,
                            server = %server_name, match_id = %r.match_id,
                            fix_attempts = prior.fix_attempts,
                            "sv_password verified: the live password matches the match password again"
                        );
                    }
                    return;
                }

                if let Err(e) = self.reservations.record_password_mismatch(r.id, now).await {
                    tracing::warn!(reservation_id = %r.id, error = %e,
                        "password check not recorded");
                    return;
                }
                if prior.ok != Some(false) {
                    tracing::warn!(
                        reservation_id = %r.id, server_id = %server_id,
                        server = %server_name, match_id = %r.match_id,
                        previous = if prior.ok.is_some() { "ok" } else { "unknown" },
                        enforce = self.enforce,
                        "sv_password MISMATCH: the live password is not the one players were given"
                    );
                }
                if self.enforce {
                    self.maybe_fix(server_id, server_name, r, now).await;
                }
            }
        }
    }

    /// Claim and start one automatic re-apply, if the limits allow.
    async fn maybe_fix(
        &self,
        server_id: GameServerId,
        server_name: &str,
        r: &ServerReservation,
        now: chrono::DateTime<Utc>,
    ) {
        let not_since = now - Duration::seconds(PASSWORD_FIX_MIN_INTERVAL_SECS);
        let attempt = match self
            .reservations
            .claim_password_fix(r.id, now, not_since, PASSWORD_FIX_MAX_ATTEMPTS)
            .await
        {
            Ok(Some(n)) => n,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(reservation_id = %r.id, error = %e,
                    "password re-apply not claimed");
                return;
            }
        };
        let checker = self.clone();
        let reservation = r.clone();
        let server_name = server_name.to_string();
        tokio::spawn(async move {
            let outcome = checker.reapply(server_id, &reservation, None).await;
            if outcome.applied {
                tracing::info!(
                    reservation_id = %reservation.id, server_id = %server_id,
                    server = %server_name, match_id = %reservation.match_id,
                    attempt, max_attempts = PASSWORD_FIX_MAX_ATTEMPTS,
                    verified = ?outcome.verified,
                    "sv_password re-applied automatically"
                );
            } else {
                tracing::warn!(
                    reservation_id = %reservation.id, server_id = %server_id,
                    server = %server_name, attempt,
                    error = outcome.error.as_deref().unwrap_or("unknown"),
                    "automatic sv_password re-apply failed"
                );
            }
            if attempt >= PASSWORD_FIX_MAX_ATTEMPTS && outcome.verified != Some(true) {
                tracing::warn!(
                    reservation_id = %reservation.id, server_id = %server_id,
                    server = %server_name, match_id = %reservation.match_id,
                    attempts = attempt,
                    "sv_password still not verified after the last automatic re-apply; \
                     leaving the mismatch for an admin (console: Re-apply match password)"
                );
            }
        });
    }

    /// Send `set_password` with the reservation's connect password, audit
    /// it (`admin` = `None` for the portal itself), and — for an admin's
    /// re-apply the agent verified — record the match at once.
    pub async fn reapply(
        &self,
        server_id: GameServerId,
        reservation: &ServerReservation,
        admin: Option<UserId>,
    ) -> ReapplyOutcome {
        let password = reservation.connect_password.as_str();
        let outcome = if settable_password(password) {
            self.send(server_id, password).await
        } else {
            ReapplyOutcome {
                applied: false,
                verified: None,
                error: Some("the reservation's password has characters the agent refuses".into()),
                unsupported: false,
            }
        };

        let output = match (&outcome.error, outcome.verified) {
            (Some(e), _) => e.clone(),
            (None, Some(v)) => format!("applied; verified: {v}"),
            (None, None) => "applied; read-back inconclusive".to_string(),
        };
        let row = CreateAdminServerCommand {
            server_id,
            reservation_id: Some(reservation.id),
            admin_user_id: admin,
            kind: SET_PASSWORD_KIND.to_string(),
            command: SET_PASSWORD_AUDITED.to_string(),
            output: Some(console::sanitise_output(&output, AUDIT_OUTPUT_MAX)),
            ok: outcome.applied,
            force: false,
        };
        if let Err(e) = self.audit.insert(row).await {
            tracing::error!(server_id = %server_id, error = %e, "set_password audit row not written");
        }

        // Automatic attempts were stamped when claimed, and only a heartbeat
        // confirms their verdict (and resets the counter), so a read-back
        // that is reverted again before the next heartbeat still counts.
        // An admin's re-apply is stamped here, and its verified read-back
        // stands as a verdict at once.
        if outcome.applied && admin.is_some() {
            let now = Utc::now();
            let mut stamped = self
                .reservations
                .mark_password_reapplied(reservation.id, now)
                .await;
            if stamped.is_ok() && outcome.verified == Some(true) {
                stamped = self
                    .reservations
                    .record_password_match(reservation.id, now)
                    .await;
            }
            if let Err(e) = stamped {
                tracing::warn!(reservation_id = %reservation.id, error = %e,
                    "password re-apply not recorded");
            }
        }
        outcome
    }

    async fn send(&self, server_id: GameServerId, password: &str) -> ReapplyOutcome {
        let sent = self
            .agent_manager
            .try_send_command(
                server_id,
                AgentCommand::SetPassword {
                    password: password.to_string(),
                },
            )
            .await;
        match sent {
            Ok(outcome) if outcome.ok => {
                let verified = outcome
                    .output
                    .as_deref()
                    .and_then(|o| serde_json::from_str::<serde_json::Value>(o).ok())
                    .and_then(|v| v.get("verified").and_then(serde_json::Value::as_bool));
                ReapplyOutcome {
                    applied: true,
                    verified,
                    error: None,
                    unsupported: false,
                }
            }
            Ok(outcome) => {
                let reason = outcome
                    .error
                    .or(outcome.output)
                    .unwrap_or_else(|| "agent reported failure".into());
                let unsupported = reason.trim_start().starts_with("unknown command");
                ReapplyOutcome {
                    applied: false,
                    verified: None,
                    error: Some(mask(&reason, password)),
                    unsupported,
                }
            }
            Err(e) => ReapplyOutcome {
                applied: false,
                verified: None,
                error: Some(e.to_string()),
                unsupported: false,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mask;

    #[test]
    fn mask_hides_every_occurrence() {
        assert_eq!(mask("bad pw abc and abc", "abc"), "bad pw **** and ****");
        assert_eq!(mask("nothing here", ""), "nothing here");
    }
}
