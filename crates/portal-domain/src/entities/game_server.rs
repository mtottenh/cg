//! Game-server domain entities.
//!
//! A [`GameServer`] is a registered CS2 host running MatchZy plus the
//! portal-server-agent. The portal never stores RCON credentials; its only
//! control channel is the agent's outbound mTLS connection, identified by
//! an issued [`AgentCertificate`]. Design: docs/matchzy-integration.md §4.

use chrono::{DateTime, Utc};
use portal_core::ids::{
    AdminServerCommandId, GameId, GameServerId, MatchSubstitutionId, PlayerId, ServerAgentCertId,
    ServerBookingId, ServerEventId, ServerReservationId, TournamentId, TournamentMatchId,
    TournamentRegistrationId, UserId,
};
use portal_core::types::{
    AgentGamestate, GameServerStatus, ReservationKind, ReservationStatus, SubstitutionKind,
    SubstitutionSource, SubstitutionStatus,
};
use std::net::IpAddr;

/// A registered game server.
#[derive(Debug, Clone)]
pub struct GameServer {
    pub id: GameServerId,
    pub name: String,
    pub game_id: GameId,

    /// Address players connect to (`connect ip:port`).
    pub ip_address: IpAddr,
    pub port: u16,
    pub gotv_port: Option<u16>,
    pub region: String,

    /// Admin kill-switch; a disabled server is never allocated.
    pub enabled: bool,
    /// Whether PUG reservations may take this server.
    pub allow_pugs: bool,
    pub status: GameServerStatus,
    pub current_match_id: Option<TournamentMatchId>,

    /// Serial of the currently-valid agent client certificate.
    pub agent_cert_serial: Option<String>,
    pub agent_cert_expires_at: Option<DateTime<Utc>>,
    pub agent_version: Option<String>,
    pub last_heartbeat_at: Option<DateTime<Utc>>,
    pub last_gamestate: Option<AgentGamestate>,
    /// Engine map name from the last heartbeat that carried a CS2 `status`
    /// (agent 0.2.0+); absent for older agents.
    pub last_map: Option<String>,
    /// Humans plus bots connected at that heartbeat.
    pub last_player_count: Option<i32>,
    /// That heartbeat's raw `status` output, player addresses redacted.
    pub last_status_output: Option<String>,
    /// When the last `status` was received; the console treats an agent
    /// without one as "does not send status", never as "empty server".
    pub last_status_at: Option<DateTime<Utc>>,

    /// One-time enrollment token (SHA-256 hex) and its expiry.
    pub enrollment_token_hash: Option<String>,
    pub enrollment_token_expires_at: Option<DateTime<Utc>>,

    /// Whether a server-scoped demo-upload token has been minted. The hash
    /// itself never leaves the database layer.
    pub has_demo_token: bool,

    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl GameServer {
    /// The `ip:port` string players use to connect.
    #[must_use]
    pub fn connect_address(&self) -> String {
        format!("{}:{}", self.ip_address, self.port)
    }

    /// Whether a heartbeat has been seen within `staleness`.
    #[must_use]
    pub fn heartbeat_fresh(&self, staleness: chrono::Duration, now: DateTime<Utc>) -> bool {
        self.last_heartbeat_at
            .is_some_and(|at| now - at <= staleness)
    }

    /// Whether the server currently holds a valid (unexpired) enrollment token.
    #[must_use]
    pub fn enrollment_open(&self, now: DateTime<Utc>) -> bool {
        self.enrollment_token_hash.is_some()
            && self.enrollment_token_expires_at.is_some_and(|at| at > now)
    }
}

/// An issued agent client certificate (§4.1).
///
/// Caddy verifies chain + validity against the portal CA; the API resolves
/// the presented serial to a row here for revocation and server binding.
#[derive(Debug, Clone)]
pub struct AgentCertificate {
    pub id: ServerAgentCertId,
    pub server_id: GameServerId,
    /// Hex-encoded certificate serial number.
    pub serial: String,
    /// SHA-256 fingerprint of the DER certificate, hex-encoded.
    pub fingerprint_sha256: String,
    pub not_before: DateTime<Utc>,
    pub not_after: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub issued_at: DateTime<Utc>,
}

impl AgentCertificate {
    /// Whether this certificate authenticates an agent right now.
    #[must_use]
    pub fn is_valid(&self, now: DateTime<Utc>) -> bool {
        self.revoked_at.is_none() && self.not_before <= now && now < self.not_after
    }
}

/// A scheduled event hold on a server (§6.7).
///
/// A booking scoped to a tournament reserves the server for that event's
/// matches; a `tournament_id: None` booking is a hard hold (maintenance,
/// community night) excluding the server from all allocation in the window.
#[derive(Debug, Clone)]
pub struct ServerBooking {
    pub id: ServerBookingId,
    pub server_id: GameServerId,
    pub tournament_id: Option<TournamentId>,
    pub reason: Option<String>,
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
    pub created_by: UserId,
    pub created_at: DateTime<Utc>,
}

impl ServerBooking {
    /// Whether the booking window covers `at`.
    #[must_use]
    pub fn covers(&self, at: DateTime<Utc>) -> bool {
        self.starts_at <= at && at < self.ends_at
    }
}

/// A heartbeat report from a connected agent.
#[derive(Debug, Clone)]
pub struct HeartbeatUpdate {
    pub agent_version: String,
    /// Whether the agent could reach the game server's RCON.
    pub rcon_ok: bool,
    /// MatchZy gamestate from `get5_status` (None when RCON was unreachable).
    pub gamestate: Option<AgentGamestate>,
    /// The `matchid` MatchZy reports as loaded, if any.
    pub reported_matchzy_id: Option<i64>,
    /// Parsed from the heartbeat's `status_output` (agent 0.2.0+).
    pub last_map: Option<String>,
    pub last_player_count: Option<i32>,
    /// The raw `status_output`, already bounded and with addresses redacted.
    pub status_output: Option<String>,
}

/// One console command an admin sent to a game server (the audit row).
#[derive(Debug, Clone)]
pub struct AdminServerCommand {
    pub id: AdminServerCommandId,
    pub server_id: GameServerId,
    pub reservation_id: Option<ServerReservationId>,
    /// `None` when the portal sent it on its own (automatic `sv_password`
    /// re-apply).
    pub admin_user_id: Option<UserId>,
    /// `raw`, `map_change`, `action:<name>`, `update_result:<op>` or
    /// `set_password`.
    pub kind: String,
    /// What was sent, secrets masked.
    pub command: String,
    pub output: Option<String>,
    pub ok: bool,
    pub force: bool,
    pub created_at: DateTime<Utc>,
}

/// A match's claim on a server for one play-through (§4).
///
/// `matchzy_id` is the integer `matchid` MatchZy requires; it is also the
/// correlation key on every webhook event and the config-fetch URL.
#[derive(Debug, Clone)]
pub struct ServerReservation {
    pub id: ServerReservationId,
    /// `None` while queued (`pending`) — allocation assigns the server.
    pub server_id: Option<GameServerId>,
    pub match_id: TournamentMatchId,
    pub matchzy_id: i64,
    pub status: ReservationStatus,
    /// match (tournament) or pug — pugs queue behind matches and only take
    /// servers with `allow_pugs`.
    pub kind: ReservationKind,

    /// `sv_password` players use; shown only to participants + admins.
    pub connect_password: String,
    pub gotv_password: Option<String>,
    /// SHA-256 of the one-time config-fetch bearer token.
    pub config_token_hash: String,
    /// SHA-256 of the per-reservation event-webhook bearer token.
    pub event_token_hash: String,
    pub config_token_expires_at: DateTime<Utc>,

    /// The exact MatchZy config served (audit + rebuild-on-reassignment).
    pub match_config: Option<serde_json::Value>,

    pub config_fetched_at: Option<DateTime<Utc>>,
    /// Fetches served against the current config token (capped, §6.2).
    pub config_fetch_count: i32,
    pub went_live_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub failure_reason: Option<String>,
    pub retry_count: i32,
    /// Whether the live `sv_password` matches `connect_password` (agent
    /// 0.4.0+ heartbeats).
    pub password_check: PasswordCheck,

    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// The portal's last verdict on a reservation's live `sv_password`.
///
/// Only the verdict is kept: neither the live value nor its hash.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PasswordCheck {
    /// When a heartbeat last carried a verdict.
    pub checked_at: Option<DateTime<Utc>>,
    /// `None` = never checked, or the agent cannot report it.
    pub ok: Option<bool>,
    /// When the current mismatch was first seen.
    pub mismatch_since: Option<DateTime<Utc>>,
    /// Consecutive automatic re-applies; reset only once the password has
    /// held for a few heartbeats in a row.
    pub fix_attempts: i32,
    /// When the password was last re-applied (automatically or by an admin).
    pub last_fix_at: Option<DateTime<Utc>>,
    /// Matching heartbeats in a row.
    pub match_streak: i32,
    /// Mismatching heartbeats in a row (a mismatch becomes the verdict
    /// only once this reaches the confirmation threshold).
    pub mismatch_streak: i32,
    /// Every automatic re-apply on the reservation; never reset.
    pub fix_total: i32,
}

impl ServerReservation {
    /// Fetches allowed per minted config token (§6.2 — MatchZy may retry).
    pub const MAX_CONFIG_FETCHES: i32 = 5;

    /// Whether the config endpoint may still serve this reservation's config.
    ///
    /// An allocated `pending` reservation counts: the portal marks it
    /// `configuring` only once the agent has answered the load command, and
    /// MatchZy can fetch the config before that answer arrives. Refusing it
    /// then cost a ~2 minute re-drive. The per-load token still gates it.
    #[must_use]
    pub fn config_fetchable(&self, now: DateTime<Utc>) -> bool {
        let allocated_pending =
            self.status == ReservationStatus::Pending && self.server_id.is_some();
        (allocated_pending
            || matches!(
                self.status,
                ReservationStatus::Configuring | ReservationStatus::Ready
            ))
            && self.config_token_expires_at > now
            && self.config_fetch_count < Self::MAX_CONFIG_FETCHES
    }
}

/// A raw MatchZy webhook event, stored before processing (§6.4).
#[derive(Debug, Clone)]
pub struct ServerEvent {
    pub id: ServerEventId,
    pub reservation_id: Option<ServerReservationId>,
    pub server_id: Option<GameServerId>,
    pub event_type: String,
    pub map_number: Option<i32>,
    pub round_number: Option<i32>,
    pub payload: serde_json::Value,
    pub processed: bool,
    pub processed_at: Option<DateTime<Utc>>,
    pub processing_error: Option<String>,
    pub received_at: DateTime<Utc>,
}

/// A mid-series substitution request (§6.8).
///
/// A substitution creates new effective-roster state from
/// `from_game_number` onward; history is never rewritten (game 1's demo
/// still validates against the original five).
#[derive(Debug, Clone)]
pub struct MatchSubstitution {
    pub id: MatchSubstitutionId,
    pub match_id: TournamentMatchId,
    /// The side being substituted.
    pub registration_id: TournamentRegistrationId,
    pub reservation_id: Option<ServerReservationId>,
    pub kind: SubstitutionKind,
    pub source: SubstitutionSource,
    /// `None` for an `add`.
    pub player_out_id: Option<PlayerId>,
    /// `None` for `short`/`remove`.
    pub player_in_id: Option<PlayerId>,
    pub from_game_number: i32,
    pub status: SubstitutionStatus,
    pub requested_by: UserId,
    pub approved_by: Option<UserId>,
    pub failure_reason: Option<String>,
    /// Admin note.
    pub reason: Option<String>,
    /// Rule warnings shown at request time (majority rule).
    pub warnings: Vec<String>,
    /// Failed apply attempts so far.
    pub attempts: i32,
    /// When the incoming player was added on the server.
    pub in_applied_at: Option<DateTime<Utc>>,
    pub applied_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
