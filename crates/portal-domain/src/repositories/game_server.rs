//! Game-server repository traits.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use portal_core::errors::DomainError;
use portal_core::ids::{
    GameId, GameServerId, MatchSubstitutionId, PlayerId, ServerBookingId, ServerEventId,
    ServerReservationId, TournamentId, TournamentMatchId, TournamentRegistrationId, UserId,
};
use portal_core::types::{
    AgentGamestate, GameServerStatus, ReservationStatus, SubstitutionKind, SubstitutionSource,
    SubstitutionStatus,
};
use std::net::IpAddr;

use crate::entities::{
    AdminServerCommand, AgentCertificate, GameServer, MatchSubstitution, ServerBooking,
    ServerEvent, ServerReservation,
};

/// Fields for registering a new game server.
#[derive(Debug, Clone)]
pub struct CreateGameServer {
    pub id: GameServerId,
    pub name: String,
    pub game_id: GameId,
    pub ip_address: IpAddr,
    pub port: u16,
    pub gotv_port: Option<u16>,
    pub region: String,
}

/// Partial update of a game server's registration fields.
///
/// `None` leaves the column unchanged.
#[derive(Debug, Clone, Default)]
pub struct UpdateGameServer {
    pub name: Option<String>,
    pub ip_address: Option<IpAddr>,
    pub port: Option<u16>,
    pub gotv_port: Option<Option<u16>>,
    pub region: Option<String>,
    pub enabled: Option<bool>,
    pub allow_pugs: Option<bool>,
}

/// Heartbeat-derived column updates applied atomically.
#[derive(Debug, Clone)]
pub struct RecordHeartbeat {
    pub agent_version: String,
    pub gamestate: Option<AgentGamestate>,
    pub status: GameServerStatus,
    pub at: DateTime<Utc>,
    /// Present only when the heartbeat carried a CS2 `status` (agent
    /// 0.2.0+); the status columns are left untouched otherwise.
    pub cs2_status: Option<HeartbeatStatus>,
}

/// What a heartbeat's `status_output` said, ready to store.
#[derive(Debug, Clone)]
pub struct HeartbeatStatus {
    pub map: Option<String>,
    pub player_count: Option<i32>,
    pub raw_output: String,
}

/// Repository for registered game servers.
#[async_trait]
pub trait GameServerRepository: Send + Sync + 'static {
    async fn create(&self, server: CreateGameServer) -> Result<GameServer, DomainError>;

    async fn find_by_id(&self, id: GameServerId) -> Result<Option<GameServer>, DomainError>;

    /// All servers, newest first (admin registry view).
    async fn list_all(&self) -> Result<Vec<GameServer>, DomainError>;

    async fn update(
        &self,
        id: GameServerId,
        update: UpdateGameServer,
    ) -> Result<GameServer, DomainError>;

    async fn delete(&self, id: GameServerId) -> Result<(), DomainError>;

    async fn set_status(
        &self,
        id: GameServerId,
        status: GameServerStatus,
    ) -> Result<(), DomainError>;

    /// Store a freshly minted (hashed) enrollment token.
    async fn set_enrollment_token(
        &self,
        id: GameServerId,
        token_hash: &str,
        expires_at: DateTime<Utc>,
    ) -> Result<(), DomainError>;

    /// Resolve an enrollment token hash to its server (unexpired tokens only).
    async fn find_by_enrollment_token_hash(
        &self,
        token_hash: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<GameServer>, DomainError>;

    /// Consume the enrollment token and record the issued cert identity.
    async fn complete_enrollment(
        &self,
        id: GameServerId,
        cert_serial: &str,
        cert_expires_at: DateTime<Utc>,
    ) -> Result<(), DomainError>;

    /// Clear the agent cert identity (revocation).
    async fn clear_agent_cert(&self, id: GameServerId) -> Result<(), DomainError>;

    /// Store the server-scoped demo-upload token hash (minted at
    /// enrollment; lives in the server's permanent MatchZy config, §6.3).
    async fn set_demo_token(&self, id: GameServerId, token_hash: &str) -> Result<(), DomainError>;

    /// Resolve a demo-upload token hash to its server.
    async fn find_by_demo_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<GameServer>, DomainError>;

    /// Apply a heartbeat's column updates.
    async fn record_heartbeat(
        &self,
        id: GameServerId,
        heartbeat: RecordHeartbeat,
    ) -> Result<(), DomainError>;

    /// Mark every non-offline server without a heartbeat since `cutoff` as
    /// offline. Returns the ids transitioned.
    async fn mark_stale_offline(
        &self,
        cutoff: DateTime<Utc>,
    ) -> Result<Vec<GameServerId>, DomainError>;
}

/// Fields for recording an issued agent certificate.
#[derive(Debug, Clone)]
pub struct CreateAgentCertificate {
    pub server_id: GameServerId,
    pub serial: String,
    pub fingerprint_sha256: String,
    pub not_before: DateTime<Utc>,
    pub not_after: DateTime<Utc>,
}

/// Repository for issued agent client certificates.
#[async_trait]
pub trait AgentCertRepository: Send + Sync + 'static {
    async fn create(&self, cert: CreateAgentCertificate) -> Result<AgentCertificate, DomainError>;

    /// Look up a certificate by its hex serial (revoked rows included —
    /// callers check [`AgentCertificate::is_valid`]).
    async fn find_by_serial(&self, serial: &str) -> Result<Option<AgentCertificate>, DomainError>;

    /// Revoke every unrevoked certificate for a server. Returns the count.
    async fn revoke_for_server(&self, server_id: GameServerId) -> Result<u64, DomainError>;
}

/// Fields for creating a booking.
#[derive(Debug, Clone)]
pub struct CreateServerBooking {
    pub id: ServerBookingId,
    pub server_id: GameServerId,
    pub tournament_id: Option<TournamentId>,
    pub reason: Option<String>,
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
    pub created_by: UserId,
}

/// Repository for scheduled server bookings (§6.7).
#[async_trait]
pub trait ServerBookingRepository: Send + Sync + 'static {
    async fn create(&self, booking: CreateServerBooking) -> Result<ServerBooking, DomainError>;

    async fn find_by_id(&self, id: ServerBookingId) -> Result<Option<ServerBooking>, DomainError>;

    /// Bookings for a server whose window ends after `after`, soonest first.
    async fn list_for_server(
        &self,
        server_id: GameServerId,
        after: DateTime<Utc>,
    ) -> Result<Vec<ServerBooking>, DomainError>;

    /// Bookings covering the instant `at` for a server.
    async fn find_covering(
        &self,
        server_id: GameServerId,
        at: DateTime<Utc>,
    ) -> Result<Vec<ServerBooking>, DomainError>;

    async fn delete(&self, id: ServerBookingId) -> Result<(), DomainError>;
}

/// Fields for creating a reservation (tokens pre-hashed by the service).
#[derive(Debug, Clone)]
pub struct CreateServerReservation {
    pub id: ServerReservationId,
    pub match_id: TournamentMatchId,
    pub kind: portal_core::types::ReservationKind,
    pub connect_password: String,
    pub gotv_password: Option<String>,
    pub config_token_hash: String,
    pub event_token_hash: String,
    pub config_token_expires_at: DateTime<Utc>,
}

/// Repository for match server reservations.
/// A restore whose substitutions must be re-applied once it has loaded.
#[derive(Debug, Clone, Copy)]
pub struct ScheduleSubstitutionReapply<'a> {
    pub generation: uuid::Uuid,
    pub backup_key: Option<&'a str>,
    /// The backup's map and round, as MatchZy's `backup_loaded` reports
    /// them (`None`: unknown, any `backup_loaded` matches).
    pub map_number: Option<i32>,
    pub round_number: Option<i32>,
    pub note: &'a str,
}

/// Re-applying a match's substitutions after a MatchZy backup restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubstitutionReapply {
    /// The scheduled restore this state belongs to.
    pub generation: Option<uuid::Uuid>,
    /// When the restore was requested; `None` once nothing is outstanding.
    pub since: Option<DateTime<Utc>>,
    /// Storage key of the restored backup (its rosters are what MatchZy
    /// has after the restore).
    pub backup_key: Option<String>,
    /// When MatchZy reported the restore loaded.
    pub loaded_at: Option<DateTime<Utc>>,
    /// The latest outcome, for the admin views.
    pub note: Option<String>,
    /// When the re-apply was abandoned.
    pub gave_up_at: Option<DateTime<Utc>>,
}

#[async_trait]
pub trait ServerReservationRepository: Send + Sync + 'static {
    /// Create a queued (`pending`, serverless) reservation. Fails on the
    /// one-live-reservation-per-match unique index if one already exists.
    async fn create_pending(
        &self,
        create: CreateServerReservation,
    ) -> Result<ServerReservation, DomainError>;

    /// Atomically pick an eligible server (§6.7 predicate, `FOR UPDATE
    /// SKIP LOCKED`), assign it to the pending reservation, and mark the
    /// server `reserved` with `current_match_id` set — one transaction.
    ///
    /// Eligibility: enabled, `available`, matching game, fresh heartbeat,
    /// idle gamestate, and no booking covering `now` for a different
    /// tournament. Servers with a booking for `tournament_id` sort first.
    /// Returns `None` when no server qualifies (reservation untouched).
    async fn allocate(
        &self,
        id: ServerReservationId,
        game_id: GameId,
        tournament_id: TournamentId,
        region: Option<&str>,
        heartbeat_cutoff: DateTime<Utc>,
        now: DateTime<Utc>,
        scheduled_at: Option<DateTime<Utc>>,
        for_pug: bool,
    ) -> Result<Option<(ServerReservation, GameServer)>, DomainError>;

    /// Terminalize a reservation and free its server in one transaction:
    /// the reservation gets `final_status` (+ optional reason), and the
    /// server — if this reservation holds it — returns to `available`
    /// with `current_match_id` cleared.
    async fn release(
        &self,
        id: ServerReservationId,
        final_status: ReservationStatus,
        reason: Option<&str>,
    ) -> Result<(), DomainError>;

    async fn find_by_id(
        &self,
        id: ServerReservationId,
    ) -> Result<Option<ServerReservation>, DomainError>;

    async fn find_by_matchzy_id(
        &self,
        matchzy_id: i64,
    ) -> Result<Option<ServerReservation>, DomainError>;

    /// The live (pending/configuring/ready/live) reservation for a match.
    async fn find_live_by_match(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Option<ServerReservation>, DomainError>;

    /// Most recent reservation for a match regardless of status.
    async fn find_latest_by_match(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Option<ServerReservation>, DomainError>;

    /// Whether the server currently holds a live reservation.
    async fn has_live_for_server(&self, server_id: GameServerId) -> Result<bool, DomainError>;

    /// The live reservation currently holding this server, if any.
    async fn find_live_by_server(
        &self,
        server_id: GameServerId,
    ) -> Result<Option<ServerReservation>, DomainError>;

    /// The live reservations holding any of these servers (admin list).
    async fn list_live_by_servers(
        &self,
        server_ids: &[GameServerId],
    ) -> Result<Vec<ServerReservation>, DomainError>;

    /// The live `sv_password` matched at `at`: verdict `ok`, any mismatch
    /// cleared, the match streak extended. The consecutive re-apply counter
    /// resets only once the streak reaches `reset_after` (the total never
    /// resets).
    async fn record_password_match(
        &self,
        id: ServerReservationId,
        at: DateTime<Utc>,
        reset_after: i32,
    ) -> Result<(), DomainError>;

    /// The live `sv_password` did not match at `at`. The mismatch streak
    /// grows when the previous mismatch reading was at or after
    /// `streak_since`, else starts again at 1. Only once it reaches
    /// `confirm_after` does the verdict become a mismatch, dated from the
    /// streak's first reading (a mismatch already running keeps its
    /// `mismatch_since`). Returns whether the verdict is now a mismatch.
    async fn record_password_mismatch(
        &self,
        id: ServerReservationId,
        at: DateTime<Utc>,
        confirm_after: i32,
        streak_since: DateTime<Utc>,
    ) -> Result<bool, DomainError>;

    /// Forget the verdict, the streaks and the consecutive re-apply count:
    /// the agent no longer reports the password. The lifetime total stays.
    async fn clear_password_check(&self, id: ServerReservationId) -> Result<(), DomainError>;

    /// Atomically claim one automatic re-apply: only while the verdict is
    /// a mismatch, fewer than `max_attempts` have been made in a row and
    /// fewer than `max_total` ever, and none since `not_since`. Returns the
    /// attempt's number in the run and in total (1-based), or `None` when
    /// the claim is refused — so two racing heartbeats never both send.
    async fn claim_password_fix(
        &self,
        id: ServerReservationId,
        at: DateTime<Utc>,
        not_since: DateTime<Utc>,
        max_attempts: i32,
        max_total: i32,
    ) -> Result<Option<(i32, i32)>, DomainError>;

    /// Stamp a re-apply an admin sent (not counted as an automatic attempt).
    async fn mark_password_reapplied(
        &self,
        id: ServerReservationId,
        at: DateTime<Utc>,
    ) -> Result<(), DomainError>;

    /// `applying` substitution retry sweep support: not here — see
    /// [`MatchSubstitutionRepository::list_applying`].
    ///
    /// Count of queued reservations created before `before` (queue position).
    async fn count_pending_before(&self, before: DateTime<Utc>) -> Result<i64, DomainError>;

    async fn set_status(
        &self,
        id: ServerReservationId,
        status: ReservationStatus,
    ) -> Result<(), DomainError>;

    /// Terminal failure with a human-readable reason.
    async fn mark_failed(&self, id: ServerReservationId, reason: &str) -> Result<(), DomainError>;

    /// Replace the config-fetch token (a fresh one is minted per load
    /// attempt, §6.6).
    async fn set_config_token(
        &self,
        id: ServerReservationId,
        token_hash: &str,
        expires_at: DateTime<Utc>,
    ) -> Result<(), DomainError>;

    /// Store the generated MatchZy config JSON.
    async fn store_config(
        &self,
        id: ServerReservationId,
        config: &serde_json::Value,
    ) -> Result<(), DomainError>;

    async fn mark_config_fetched(
        &self,
        id: ServerReservationId,
        at: DateTime<Utc>,
    ) -> Result<(), DomainError>;

    /// Status `live`. `went_live_at` keeps the FIRST map's time: MatchZy
    /// sends `going_live` for every map, and a later map must not restamp
    /// when the series went live (per-map times are on
    /// `tournament_match_games.started_at`).
    async fn mark_live(
        &self,
        id: ServerReservationId,
        at: DateTime<Utc>,
    ) -> Result<(), DomainError>;

    async fn mark_completed(
        &self,
        id: ServerReservationId,
        at: DateTime<Utc>,
    ) -> Result<(), DomainError>;

    /// Bump the retry counter, returning the new value.
    async fn increment_retry(&self, id: ServerReservationId) -> Result<i32, DomainError>;

    /// Touch `updated_at` (event-activity marker for staleness detection).
    async fn touch(&self, id: ServerReservationId) -> Result<(), DomainError>;

    /// Schedule re-applying the match's substitutions after a backup
    /// restore, as generation `generation`: outstanding from now, waiting
    /// for MatchZy's `backup_loaded` for `map_number`/`round_number`. Any
    /// earlier restore's re-apply is superseded.
    async fn schedule_substitutions_reapply(
        &self,
        id: ServerReservationId,
        schedule: ScheduleSubstitutionReapply<'_>,
    ) -> Result<(), DomainError>;

    /// MatchZy reported a restore of `map_number`/`round_number` loaded.
    /// Returns the generation it was matched to, `None` when no outstanding
    /// restore is for that map and round (a superseded restore's event).
    async fn mark_substitutions_reapply_loaded(
        &self,
        id: ServerReservationId,
        map_number: Option<i32>,
        round_number: Option<i32>,
    ) -> Result<Option<uuid::Uuid>, DomainError>;

    /// Claim an outstanding, loaded re-apply for one attempt (a lease, so
    /// two events do not both send it). `None` when there is nothing to do.
    async fn claim_substitutions_reapply(
        &self,
        id: ServerReservationId,
    ) -> Result<Option<SubstitutionReapply>, DomainError>;

    /// Record the outcome of an attempt for `generation`; a no-op when a
    /// later restore has superseded it. `finished` (done or given up)
    /// clears the outstanding re-apply; otherwise it stays, unclaimed.
    async fn settle_substitutions_reapply(
        &self,
        id: ServerReservationId,
        generation: uuid::Uuid,
        note: &str,
        finished: bool,
        gave_up: bool,
    ) -> Result<bool, DomainError>;

    /// The re-apply state, `None` when no restore ever needed one.
    async fn substitutions_reapply(
        &self,
        id: ServerReservationId,
    ) -> Result<Option<SubstitutionReapply>, DomainError>;

    /// Reservations with a re-apply outstanding since before `cutoff`.
    async fn list_overdue_substitutions_reapply(
        &self,
        cutoff: DateTime<Utc>,
    ) -> Result<Vec<ServerReservationId>, DomainError>;

    /// Reservations still waiting for a server.
    async fn list_pending(&self, limit: i64) -> Result<Vec<ServerReservation>, DomainError>;

    /// Live reservations (`pending`/`configuring`/`ready`/`live`) whose
    /// match is already over — completed, forfeited or cancelled without
    /// the server ever reporting a series end.
    async fn list_live_for_finished_matches(
        &self,
        limit: i64,
    ) -> Result<Vec<ServerReservation>, DomainError>;

    /// `configuring` reservations not updated since `before` (load retry).
    async fn list_stuck_configuring(
        &self,
        before: DateTime<Utc>,
    ) -> Result<Vec<ServerReservation>, DomainError>;

    /// `ready`/`live` reservations with no activity since `before`
    /// (missed-webhook reconciliation, §6.6).
    async fn list_active_stale(
        &self,
        before: DateTime<Utc>,
    ) -> Result<Vec<ServerReservation>, DomainError>;
}

/// Fields for inserting a raw webhook event.
#[derive(Debug, Clone)]
pub struct CreateServerEvent {
    pub reservation_id: Option<ServerReservationId>,
    pub server_id: GameServerId,
    pub event_type: String,
    pub map_number: Option<i32>,
    pub round_number: Option<i32>,
    pub payload: serde_json::Value,
}

/// Repository for raw MatchZy webhook events.
#[async_trait]
pub trait ServerEventRepository: Send + Sync + 'static {
    /// Insert an event. Returns `None` when the dedupe index rejects it
    /// (same reservation + type + map + round already stored) — MatchZy
    /// replays become no-ops (§6.4).
    async fn insert(&self, event: CreateServerEvent) -> Result<Option<ServerEvent>, DomainError>;

    async fn mark_processed(
        &self,
        id: ServerEventId,
        error: Option<&str>,
    ) -> Result<(), DomainError>;

    /// Latest round_end payload for a reservation (live-score snapshot).
    async fn latest_round_end(
        &self,
        reservation_id: ServerReservationId,
    ) -> Result<Option<ServerEvent>, DomainError>;

    /// Record a processing error WITHOUT marking processed (retried by
    /// the lifecycle sweep, §6.4).
    async fn record_processing_error(
        &self,
        id: ServerEventId,
        error: &str,
    ) -> Result<(), DomainError>;

    /// Oldest unprocessed events (excluding `backup_uploaded`, which is
    /// storage-indexing, not pipeline work).
    async fn list_unprocessed(&self, limit: i64) -> Result<Vec<ServerEvent>, DomainError>;

    /// Storage key of an uploaded round backup, by filename.
    async fn find_backup_key(
        &self,
        reservation_id: ServerReservationId,
        filename: &str,
    ) -> Result<Option<String>, DomainError>;

    /// The most recent `backup_uploaded` event for a reservation, optionally
    /// bounded to rounds `<= before_round` (restore target selection).
    async fn latest_backup(
        &self,
        reservation_id: ServerReservationId,
        before_round: Option<i32>,
    ) -> Result<Option<ServerEvent>, DomainError>;
}

/// Fields for creating a substitution request.
#[derive(Debug, Clone)]
pub struct CreateMatchSubstitution {
    pub id: MatchSubstitutionId,
    pub match_id: TournamentMatchId,
    pub registration_id: TournamentRegistrationId,
    pub reservation_id: Option<ServerReservationId>,
    pub kind: SubstitutionKind,
    pub source: SubstitutionSource,
    pub player_out_id: Option<PlayerId>,
    pub player_in_id: Option<PlayerId>,
    pub from_game_number: i32,
    pub status: SubstitutionStatus,
    pub requested_by: UserId,
    pub reason: Option<String>,
    pub warnings: Vec<String>,
}

/// The states a substitution may move to `to` from. Cancelling and
/// rejecting also need the incoming player not to be on the server yet
/// (the repository checks `in_applied_at`).
#[must_use]
pub const fn substitution_status_sources(to: SubstitutionStatus) -> &'static [&'static str] {
    match to {
        SubstitutionStatus::Pending => &["awaiting_approval"],
        SubstitutionStatus::Applying | SubstitutionStatus::Failed => &["pending", "applying"],
        SubstitutionStatus::Applied => &["pending", "applying"],
        SubstitutionStatus::Cancelled | SubstitutionStatus::Rejected => {
            &["pending", "awaiting_approval", "applying"]
        }
        SubstitutionStatus::AwaitingApproval => &[],
    }
}

/// Repository for mid-series substitutions (§6.8).
#[async_trait]
pub trait MatchSubstitutionRepository: Send + Sync + 'static {
    /// Create a request. The partial unique index rejects a second live
    /// request for the same outgoing player.
    async fn create(&self, sub: CreateMatchSubstitution) -> Result<MatchSubstitution, DomainError>;

    async fn find_by_id(
        &self,
        id: MatchSubstitutionId,
    ) -> Result<Option<MatchSubstitution>, DomainError>;

    async fn list_by_match(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Vec<MatchSubstitution>, DomainError>;

    /// Applied substitutions for a match (effective-roster computation).
    async fn list_applied_by_match(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Vec<MatchSubstitution>, DomainError>;

    /// Applied and applying substitutions for a match, oldest first: what
    /// the effective player lists (and every config rebuild) are made of.
    async fn list_effective_by_match(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Vec<MatchSubstitution>, DomainError>;

    /// Record a failed apply attempt (and its reason); returns the new
    /// attempt count. The status is left as it is.
    async fn record_attempt(
        &self,
        id: MatchSubstitutionId,
        failure_reason: &str,
    ) -> Result<i32, DomainError>;

    /// The incoming player is on the server (a swap may still be waiting
    /// for its removal half). Only an `applying` row; `false` when the row
    /// was withdrawn meanwhile.
    async fn mark_in_applied(
        &self,
        id: MatchSubstitutionId,
        at: DateTime<Utc>,
    ) -> Result<bool, DomainError>;

    /// Point an unapplied substitution at a (new) reservation.
    async fn set_reservation(
        &self,
        id: MatchSubstitutionId,
        reservation_id: Option<ServerReservationId>,
    ) -> Result<(), DomainError>;

    /// All `applying` rows (lifecycle retry sweep).
    async fn list_applying(&self, limit: i64) -> Result<Vec<MatchSubstitution>, DomainError>;

    /// `applying` rows for a reservation (halftime retry, §6.8).
    async fn list_applying_by_reservation(
        &self,
        reservation_id: ServerReservationId,
    ) -> Result<Vec<MatchSubstitution>, DomainError>;

    /// Move a row to `status`, only from the states that may lead there
    /// (see [`substitution_status_sources`]). `false` when the row was not
    /// in one of them: a cancel, reject or apply got there first.
    async fn set_status(
        &self,
        id: MatchSubstitutionId,
        status: SubstitutionStatus,
        failure_reason: Option<&str>,
        approved_by: Option<UserId>,
    ) -> Result<bool, DomainError>;

    /// Mark a `pending`/`applying` row applied; `false` when it was not.
    async fn mark_applied(
        &self,
        id: MatchSubstitutionId,
        at: DateTime<Utc>,
    ) -> Result<bool, DomainError>;
}

/// A new audit row for an admin console command.
#[derive(Debug, Clone)]
pub struct CreateAdminServerCommand {
    pub server_id: GameServerId,
    pub reservation_id: Option<ServerReservationId>,
    /// `None` for a command the portal sent on its own.
    pub admin_user_id: Option<UserId>,
    pub kind: String,
    pub command: String,
    pub output: Option<String>,
    pub ok: bool,
    pub force: bool,
}

/// Audit trail of console commands admins sent to game servers.
#[async_trait]
pub trait AdminServerCommandRepository: Send + Sync + 'static {
    async fn insert(
        &self,
        cmd: CreateAdminServerCommand,
    ) -> Result<AdminServerCommand, DomainError>;
    /// Newest first.
    async fn list_by_server(
        &self,
        server_id: GameServerId,
        limit: i64,
    ) -> Result<Vec<AdminServerCommand>, DomainError>;
    /// Raw `matchzy_addplayer`/`matchzy_removeplayer` lines run on any of a
    /// match's reservations, oldest first.
    async fn list_roster_commands_by_match(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Vec<AdminServerCommand>, DomainError>;
}
