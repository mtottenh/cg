//! Live `sv_password` verification (docs/server-console-design.md §5.6).
//!
//! Agent 0.4.0+ reports `sv_password_sha256` — the SHA-256 of the live
//! value — on every heartbeat. The portal compares it with the SHA-256 of
//! the reservation's connect password, in memory only: neither the value
//! nor either hash is logged or stored, only the verdict.

use crate::entities::PasswordCheck;
use portal_core::types::{PasswordCheckState, ReservationStatus};
use sha2::{Digest, Sha256};

/// Least time between two automatic re-applies on one reservation.
pub const PASSWORD_FIX_MIN_INTERVAL_SECS: i64 = 60;
/// Consecutive automatic re-applies before the portal stops and leaves the
/// mismatch for an admin.
pub const PASSWORD_FIX_MAX_ATTEMPTS: i32 = 5;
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

/// `major.minor.patch` of an agent version string such as `0.4.0` or
/// `0.4.0-test`; `None` when it does not parse.
fn parse_version(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.trim().trim_start_matches('v').splitn(3, '.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch_raw = parts.next()?;
    let digits: String = patch_raw.chars().take_while(char::is_ascii_digit).collect();
    let patch = digits.parse().ok()?;
    Some((major, minor, patch))
}

/// Whether an agent of this version can report and set the password:
/// `Some(false)` for a version known to be too old, `None` when the
/// version is unknown or does not parse.
#[must_use]
pub fn agent_supports_password_check(agent_version: Option<&str>) -> Option<bool> {
    agent_version
        .and_then(parse_version)
        .map(|v| v >= PASSWORD_CHECK_MIN_AGENT)
}

/// The verdict shown to admins.
#[must_use]
pub fn password_check_state(
    check: &PasswordCheck,
    agent_version: Option<&str>,
) -> PasswordCheckState {
    match check.ok {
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
        assert_eq!(
            agent_supports_password_check(Some("0.4.0-test")),
            Some(true)
        );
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
        let mut check = PasswordCheck::default();
        assert_eq!(
            password_check_state(&check, Some("0.3.0")),
            PasswordCheckState::Unsupported
        );
        assert_eq!(
            password_check_state(&check, Some("0.4.0")),
            PasswordCheckState::Unknown
        );
        assert_eq!(
            password_check_state(&check, None),
            PasswordCheckState::Unknown
        );
        check.ok = Some(false);
        assert_eq!(
            password_check_state(&check, Some("0.4.0")),
            PasswordCheckState::Mismatch
        );
        check.ok = Some(true);
        assert_eq!(
            password_check_state(&check, Some("0.4.0")),
            PasswordCheckState::Ok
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
