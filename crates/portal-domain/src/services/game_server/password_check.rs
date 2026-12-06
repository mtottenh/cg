//! Live `sv_password` verification (docs/server-console-design.md §5.6).
//!
//! Agent 0.4.0+ reports `sv_password_sha256` — the SHA-256 of the live
//! value — on every heartbeat. The portal compares it with the SHA-256 of
//! the reservation's connect password, in memory only: neither the value
//! nor either hash is logged or stored, only the verdict.

use crate::entities::{PasswordCheck, ServerReservation};
use chrono::{DateTime, Duration, Utc};
use portal_core::types::{PasswordCheckState, ReservationStatus};
use sha2::{Digest, Sha256};

/// Least time between two automatic re-applies on one reservation.
pub const PASSWORD_FIX_MIN_INTERVAL_SECS: i64 = 60;
/// Consecutive automatic re-applies before the portal pauses.
///
/// It then leaves the mismatch for an admin. The count resets only once the password has held
/// for [`PASSWORD_MATCH_STREAK_TO_RESET`] heartbeats in a row.
pub const PASSWORD_FIX_MAX_ATTEMPTS: i32 = 5;
/// Automatic re-applies on one reservation, ever.
///
/// A password that keeps
/// reverting (held for a few heartbeats, then lost again) would otherwise
/// earn a fresh budget of [`PASSWORD_FIX_MAX_ATTEMPTS`] each time; at this
/// many the portal stops for the rest of the reservation and leaves it
/// flagged for an admin.
pub const PASSWORD_FIX_MAX_TOTAL: i32 = 20;
/// Matching heartbeats in a row before the re-apply run resets.
///
/// That is ~90 s at the agent's 30 s heartbeat. A single match right
/// after a re-apply proves little: whatever reverted it may do so again.
pub const PASSWORD_MATCH_STREAK_TO_RESET: i32 = 3;
/// Mismatching heartbeats in a row before a mismatch becomes the verdict
/// (and is logged and re-applied): one stray reading — MatchZy still
/// applying its config, a map change in flight — is not acted on.
pub const PASSWORD_MISMATCH_STREAK_TO_CONFIRM: i32 = 2;
/// Mismatch readings further apart than this (2.5 heartbeats) are not "in
/// a row": the streak starts again from the later one.
pub const PASSWORD_MISMATCH_STREAK_WINDOW_SECS: i64 = 75;
/// Seconds after MatchZy fetched the match config before it is judged.
///
/// `load_match` is acknowledged before MatchZy has fetched and
/// applied the config, so a `configuring` reservation still shows the
/// server's previous password for a moment.
pub const PASSWORD_CONFIG_GRACE_SECS: i64 = 15;
/// A verdict older than this reads as `unknown`: the agent stopped
/// reporting (offline, RCON down) and the server may have changed since.
pub const PASSWORD_CHECK_STALE_SECS: i64 = 90;
/// First agent version that reports the hash and accepts `set_password`.
pub const PASSWORD_CHECK_MIN_AGENT: (u64, u64, u64) = (0, 4, 0);

/// What the agent's `set_password` accepts (`^[A-Za-z0-9_-]{1,64}$`).
#[must_use]
pub fn settable_password(password: &str) -> bool {
    (1..=64).contains(&password.len())
        && password
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Whether a reported `sv_password_sha256` is the fingerprint of
/// `password`. Case and surrounding whitespace in the report are ignored.
#[must_use]
pub fn password_fingerprint_matches(reported_sha256: &str, password: &str) -> bool {
    let expected = hex::encode(Sha256::digest(password.as_bytes()));
    reported_sha256.trim().eq_ignore_ascii_case(&expected)
}

/// Whether the reservation is far enough along for MatchZy to have applied
/// its password: `configuring`, `ready` or `live` (not a queued `pending`).
#[must_use]
pub const fn password_checkable(status: ReservationStatus) -> bool {
    matches!(
        status,
        ReservationStatus::Configuring | ReservationStatus::Ready | ReservationStatus::Live
    )
}

/// A parsed agent version: `major.minor.patch` and whether it carries a
/// semver pre-release tag (`0.4.0-rc1`, `0.4.0-dev`). Build metadata
/// (`0.4.0+abc`) is not a pre-release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AgentVersion {
    core: (u64, u64, u64),
    pre_release: bool,
}

/// `None` when `version` does not parse.
fn parse_version(version: &str) -> Option<AgentVersion> {
    let version = version.trim().trim_start_matches('v');
    let version = version.split_once('+').map_or(version, |(v, _)| v);
    let (core, pre) = version
        .split_once('-')
        .map_or((version, None), |(c, p)| (c, Some(p)));
    let mut parts = core.splitn(3, '.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    Some(AgentVersion {
        core: (major, minor, patch),
        pre_release: pre.is_some(),
    })
}

/// Whether an agent of this version can report and set the password.
///
/// `Some(false)` for a version known to be too old, `None` when the
/// version is unknown or does not parse. A pre-release of the first
/// supporting version (`0.4.0-rc1`) sorts below it, as semver has it.
#[must_use]
pub fn agent_supports_password_check(agent_version: Option<&str>) -> Option<bool> {
    agent_version.and_then(parse_version).map(|v| {
        v.core > PASSWORD_CHECK_MIN_AGENT || (v.core == PASSWORD_CHECK_MIN_AGENT && !v.pre_release)
    })
}

/// Whether a heartbeat's password may be judged against `r` at `now`.
///
/// MatchZy applies the config's `sv_password` only after it fetched the
/// config, which happens after `load_match` was acknowledged — so a
/// reservation is judged only [`PASSWORD_CONFIG_GRACE_SECS`] after the
/// fetch. A `ready`/`live` reservation without a recorded fetch is judged
/// (the config reached the server some other way).
#[must_use]
pub fn password_judgeable(r: &ServerReservation, now: DateTime<Utc>) -> bool {
    if !password_checkable(r.status) {
        return false;
    }
    match r.config_fetched_at {
        Some(at) => now >= at + Duration::seconds(PASSWORD_CONFIG_GRACE_SECS),
        None => r.status != ReservationStatus::Configuring,
    }
}

/// The verdict shown to admins at `now`. A verdict older than
/// [`PASSWORD_CHECK_STALE_SECS`] reads as `unknown`.
#[must_use]
pub fn password_check_state(
    check: &PasswordCheck,
    agent_version: Option<&str>,
    now: DateTime<Utc>,
) -> PasswordCheckState {
    let fresh = check
        .checked_at
        .is_some_and(|at| now - at <= Duration::seconds(PASSWORD_CHECK_STALE_SECS));
    match check.ok.filter(|_| fresh) {
        Some(true) => PasswordCheckState::Ok,
        Some(false) => PasswordCheckState::Mismatch,
        None if agent_supports_password_check(agent_version) == Some(false) => {
            PasswordCheckState::Unsupported
        }
        None => PasswordCheckState::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_compare_case_insensitively() {
        // sha256("pw12345678")
        let hash = hex::encode(Sha256::digest(b"pw12345678"));
        assert!(password_fingerprint_matches(&hash, "pw12345678"));
        assert!(password_fingerprint_matches(
            &format!(" {} ", hash.to_uppercase()),
            "pw12345678"
        ));
        assert!(!password_fingerprint_matches(&hash, "other"));
        // The empty password (server open) is a real value.
        let empty = hex::encode(Sha256::digest(b""));
        assert!(password_fingerprint_matches(&empty, ""));
        assert!(!password_fingerprint_matches(&empty, "pw12345678"));
    }

    #[test]
    fn versions_gate_support() {
        assert_eq!(agent_supports_password_check(Some("0.4.0")), Some(true));
        // A pre-release of 0.4.0 is older than 0.4.0.
        assert_eq!(
            agent_supports_password_check(Some("0.4.0-test")),
            Some(false)
        );
        assert_eq!(
            agent_supports_password_check(Some("0.4.0-rc1")),
            Some(false)
        );
        assert_eq!(
            agent_supports_password_check(Some("0.4.0-dev")),
            Some(false)
        );
        assert_eq!(agent_supports_password_check(Some("0.4.1-dev")), Some(true));
        assert_eq!(
            agent_supports_password_check(Some("0.4.0+g1234")),
            Some(true)
        );
        assert_eq!(agent_supports_password_check(Some("0.4")), None);
        assert_eq!(agent_supports_password_check(Some("v0.10.2")), Some(true));
        assert_eq!(agent_supports_password_check(Some("1.0.0")), Some(true));
        assert_eq!(agent_supports_password_check(Some("0.3.0")), Some(false));
        assert_eq!(
            agent_supports_password_check(Some("0.3.9-test")),
            Some(false)
        );
        assert_eq!(agent_supports_password_check(Some("dev")), None);
        assert_eq!(agent_supports_password_check(None), None);
    }

    #[test]
    fn state_follows_the_verdict_then_the_agent() {
        let now = Utc::now();
        let mut check = PasswordCheck::default();
        assert_eq!(
            password_check_state(&check, Some("0.3.0"), now),
            PasswordCheckState::Unsupported
        );
        assert_eq!(
            password_check_state(&check, Some("0.4.0"), now),
            PasswordCheckState::Unknown
        );
        assert_eq!(
            password_check_state(&check, None, now),
            PasswordCheckState::Unknown
        );
        check.checked_at = Some(now - Duration::seconds(30));
        check.ok = Some(false);
        assert_eq!(
            password_check_state(&check, Some("0.4.0"), now),
            PasswordCheckState::Mismatch
        );
        check.ok = Some(true);
        assert_eq!(
            password_check_state(&check, Some("0.4.0"), now),
            PasswordCheckState::Ok
        );
    }

    #[test]
    fn a_stale_verdict_reads_unknown() {
        let now = Utc::now();
        let mut check = PasswordCheck {
            ok: Some(true),
            checked_at: Some(now - Duration::seconds(PASSWORD_CHECK_STALE_SECS)),
            ..PasswordCheck::default()
        };
        assert_eq!(
            password_check_state(&check, Some("0.4.0"), now),
            PasswordCheckState::Ok
        );
        check.checked_at = Some(now - Duration::seconds(PASSWORD_CHECK_STALE_SECS + 1));
        assert_eq!(
            password_check_state(&check, Some("0.4.0"), now),
            PasswordCheckState::Unknown
        );
        check.ok = Some(false);
        assert_eq!(
            password_check_state(&check, Some("0.4.0"), now),
            PasswordCheckState::Unknown
        );
        // A verdict with no timestamp is not trusted either.
        check.checked_at = None;
        assert_eq!(
            password_check_state(&check, Some("0.4.0"), now),
            PasswordCheckState::Unknown
        );
    }

    #[test]
    fn settable_passwords_match_the_agents_rule() {
        assert!(settable_password("abc23456xy"));
        assert!(settable_password("A-b_9"));
        assert!(!settable_password(""));
        assert!(!settable_password("has space"));
        assert!(!settable_password("semi;colon"));
        assert!(!settable_password("quote\""));
        assert!(!settable_password(&"a".repeat(65)));
    }
}
