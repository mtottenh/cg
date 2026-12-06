//! Game-server integration services (MatchZy).
//!
//! Design: docs/matchzy-integration.md. Phase 1: registry, enrollment/CA,
//! heartbeats, bookings. Later phases add allocation, match setup, and
//! event ingestion.

pub mod ca;
pub mod password_check;
pub mod registry;
pub mod setup;
pub mod updates;

pub use ca::{AGENT_CERT_VALIDITY_DAYS, CertificateAuthority, GeneratedCa, IssuedCertificate};
pub use password_check::{
    PASSWORD_CHECK_MIN_AGENT, PASSWORD_CHECK_STALE_SECS, PASSWORD_CONFIG_GRACE_SECS,
    PASSWORD_FIX_MAX_ATTEMPTS, PASSWORD_FIX_MAX_TOTAL, PASSWORD_FIX_MIN_INTERVAL_SECS,
    PASSWORD_MATCH_STREAK_TO_RESET, PASSWORD_MISMATCH_STREAK_TO_CONFIRM,
    PASSWORD_MISMATCH_STREAK_WINDOW_SECS, agent_supports_password_check, password_check_state,
    password_checkable, password_fingerprint_matches, password_judgeable, settable_password,
};
pub use registry::{
    ENROLLMENT_TOKEN_TTL_HOURS, EnrollmentResult, GameServerRegistryService,
    HEARTBEAT_STALENESS_SECS, generate_enrollment_token, hash_token,
};
pub use setup::{derive_map_sides, generate_connect_password, generate_reservation_token};
pub use updates::{
    GameServerUpdateService, Reconciled, UPDATE_JOB_PASS_MAX, UPDATE_JOB_STALL_MINUTES,
    frame_job_id, parse_progress, parse_result,
};
