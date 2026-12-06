//! Tournament repository traits.
//!
//! These repositories handle tournament data persistence:
//!   - `TournamentRepository`: Core tournament CRUD
//!   - `TournamentStageRepository`: Multi-stage tournament stages
//!   - `TournamentBracketRepository`: Bracket structures
//!   - `TournamentRegistrationRepository`: Participant registrations
//!   - `TournamentMatchRepository`: Matches within brackets
//!   - `TournamentMatchGameRepository`: Individual games in a match series

use crate::entities::tournament::{
    GameStatus, Tournament, TournamentBracket, TournamentInvitation, TournamentMapPool,
    TournamentMatch, TournamentMatchGame, TournamentRegistration, TournamentStage,
    TournamentStanding,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use portal_core::types::{
    AdvancementRule, BracketStatus, BracketType, MatchFormat, MatchParticipantSource,
    RegistrationType, SchedulingMode, StageFormat, StageStatus, TournamentFormat, TournamentKind,
    TournamentMatchStatus, TournamentParticipantType, TournamentRegistrationStatus,
    TournamentStatus, WithdrawalPolicy,
};
use portal_core::{
    DemoMatchLinkId, DomainError, GameId, LeagueId, LeagueSeasonId, LeagueTeamSeasonId, PlayerId,
    TournamentBracketId, TournamentId, TournamentInvitationId, TournamentMapPoolId,
    TournamentMatchGameId, TournamentMatchId, TournamentRegistrationId, TournamentStageId, UserId,
};

// =============================================================================
// TOURNAMENT REPOSITORY
// =============================================================================

/// Repository trait for tournament operations.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait TournamentRepository: Send + Sync {
    /// Find a tournament by ID.
    async fn find_by_id(&self, id: TournamentId) -> Result<Option<Tournament>, DomainError>;

    /// Find a tournament by slug.
    async fn find_by_slug(&self, slug: &str) -> Result<Option<Tournament>, DomainError>;

    /// Create a new tournament.
    async fn create(&self, tournament: CreateTournament) -> Result<Tournament, DomainError>;

    /// Update a tournament.
    async fn update(
        &self,
        id: TournamentId,
        update: UpdateTournament,
    ) -> Result<Tournament, DomainError>;

    /// Update tournament status.
    async fn update_status(
        &self,
        id: TournamentId,
        status: TournamentStatus,
    ) -> Result<Tournament, DomainError>;

    /// Update tournament logo URL.
    async fn update_logo(
        &self,
        id: TournamentId,
        logo_url: Option<String>,
    ) -> Result<Tournament, DomainError>;

    /// Update tournament banner URL.
    async fn update_banner(
        &self,
        id: TournamentId,
        banner_url: Option<String>,
    ) -> Result<Tournament, DomainError>;

    /// Atomically claim the start of a tournament.
    ///
    /// Compare-and-set: transitions `scheduled`/`registration` → `in_progress`
    /// and stamps `started_at` in a single UPDATE. Returns `Some` only for the
    /// caller that wins the transition; a concurrent or retried caller (whose
    /// row no longer matches the status predicate) gets `None` and must NOT
    /// build a second bracket set. This closes the gate→build→mark race that
    /// `mark_started` (no status predicate) leaves open.
    async fn try_claim_start(&self, id: TournamentId) -> Result<Option<Tournament>, DomainError>;

    /// Set tournament started timestamp.
    async fn mark_started(&self, id: TournamentId) -> Result<Tournament, DomainError>;

    /// Set tournament completed timestamp.
    async fn mark_completed(&self, id: TournamentId) -> Result<Tournament, DomainError>;

    /// Set tournament published timestamp.
    async fn mark_published(&self, id: TournamentId) -> Result<Tournament, DomainError>;

    /// List tournaments with filters and pagination.
    async fn list(
        &self,
        filters: TournamentFilters,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<Tournament>, i64), DomainError>;

    /// List tournaments for a game.
    async fn list_by_game(
        &self,
        game_id: GameId,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<Tournament>, i64), DomainError>;

    /// List tournaments for a league.
    async fn list_by_league(
        &self,
        league_id: LeagueId,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<Tournament>, i64), DomainError>;

    /// List tournaments created by a user.
    async fn list_by_creator(
        &self,
        user_id: UserId,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<Tournament>, i64), DomainError>;

    /// Check if a slug is available.
    async fn slug_exists(&self, slug: &str) -> Result<bool, DomainError>;

    /// Count registrations for a tournament.
    async fn count_registrations(&self, id: TournamentId) -> Result<i64, DomainError>;

    /// Delete a tournament (only if draft status).
    async fn delete(&self, id: TournamentId) -> Result<(), DomainError>;

    /// Move a tournament to another league and/or season.
    ///
    /// `None` for either detaches it (a standalone tournament). Implementations
    /// write only these two columns; everything else about the tournament is
    /// left alone, and MUST refuse a season that does not belong to the
    /// league it is being filed under.
    async fn set_league_and_season(
        &self,
        id: TournamentId,
        league_id: Option<LeagueId>,
        season_id: Option<LeagueSeasonId>,
    ) -> Result<Tournament, DomainError>;

    /// Archive or restore a tournament.
    ///
    /// `Some(user)` archives it as of now; `None` restores it. The
    /// tournament's own status is left alone either way — a completed
    /// tournament that is put away is still completed when it comes back.
    async fn set_archived(
        &self,
        id: TournamentId,
        archived_by: Option<UserId>,
    ) -> Result<Tournament, DomainError>;
}

/// Data for creating a tournament.
#[derive(Debug, Clone)]
pub struct CreateTournament {
    pub game_id: GameId,
    pub league_id: Option<LeagueId>,
    pub season_id: Option<LeagueSeasonId>,
    pub name: String,
    pub slug: String,
    pub description: Option<String>,
    pub format: TournamentFormat,
    pub format_settings: serde_json::Value,
    pub participant_type: TournamentParticipantType,
    /// standard (default) or pug (hidden container).
    pub kind: TournamentKind,
    pub team_size: Option<i32>,
    pub min_participants: i32,
    pub max_participants: i32,
    pub registration_type: RegistrationType,
    pub registration_start: Option<DateTime<Utc>>,
    pub registration_end: Option<DateTime<Utc>>,
    pub check_in_required: bool,
    pub check_in_start: Option<DateTime<Utc>>,
    pub check_in_end: Option<DateTime<Utc>>,
    pub scheduling_mode: SchedulingMode,
    pub starts_at: Option<DateTime<Utc>>,
    pub default_match_format: MatchFormat,
    pub default_map_veto_format: Option<String>,
    pub withdrawal_policy: WithdrawalPolicy,
    pub rules_url: Option<String>,
    pub settings: serde_json::Value,
    pub created_by: UserId,
}

/// Data for updating a tournament.
#[derive(Debug, Clone, Default)]
pub struct UpdateTournament {
    pub name: Option<String>,
    pub slug: Option<String>,
    pub description: Option<String>,
    pub format_settings: Option<serde_json::Value>,
    pub min_participants: Option<i32>,
    pub max_participants: Option<i32>,
    pub registration_start: Option<DateTime<Utc>>,
    pub registration_end: Option<DateTime<Utc>>,
    pub check_in_required: Option<bool>,
    pub check_in_start: Option<DateTime<Utc>>,
    pub check_in_end: Option<DateTime<Utc>>,
    pub starts_at: Option<DateTime<Utc>>,
    pub ends_at: Option<DateTime<Utc>>,
    pub timezone_hint: Option<String>,
    pub default_match_format: Option<MatchFormat>,
    pub default_map_veto_format: Option<String>,
    pub prize_pool: Option<serde_json::Value>,
    pub rules_url: Option<String>,
    pub settings: Option<serde_json::Value>,
    pub withdrawal_policy: Option<WithdrawalPolicy>,
    pub scheduling_mode: Option<SchedulingMode>,
}

/// Filters for listing tournaments.
#[derive(Debug, Clone, Default)]
pub struct TournamentFilters {
    /// Include archived tournaments, and tournaments whose league is
    /// archived. Defaults to false: the player-facing answer.
    pub include_archived: bool,
    pub game_id: Option<GameId>,
    pub league_id: Option<LeagueId>,
    pub season_id: Option<LeagueSeasonId>,
    pub status: Option<TournamentStatus>,
    pub format: Option<TournamentFormat>,
    pub participant_type: Option<TournamentParticipantType>,
    pub search: Option<String>,
    pub upcoming: Option<bool>,
    pub active: Option<bool>,
}

// =============================================================================
// TOURNAMENT STAGE REPOSITORY
// =============================================================================

/// Repository trait for tournament stage operations.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait TournamentStageRepository: Send + Sync {
    /// Find a stage by ID.
    async fn find_by_id(
        &self,
        id: TournamentStageId,
    ) -> Result<Option<TournamentStage>, DomainError>;

    /// Create a new stage.
    async fn create(&self, stage: CreateTournamentStage) -> Result<TournamentStage, DomainError>;

    /// Update a stage.
    async fn update(
        &self,
        id: TournamentStageId,
        update: UpdateTournamentStage,
    ) -> Result<TournamentStage, DomainError>;

    /// Update stage status.
    async fn update_status(
        &self,
        id: TournamentStageId,
        status: StageStatus,
    ) -> Result<TournamentStage, DomainError>;

    /// Compare-and-set a stage's status: move it to `to` only if it is
    /// currently one of `from`. Returns the updated row, or `None` when the
    /// stage was not in any of `from` (someone else got there first).
    ///
    /// This is the claim that makes stage advancement single-winner: of any
    /// number of concurrent "the group stage just finished" callers, exactly
    /// one sees `Some` and generates the next stage.
    async fn compare_and_set_status(
        &self,
        id: TournamentStageId,
        from: Vec<StageStatus>,
        to: StageStatus,
    ) -> Result<Option<TournamentStage>, DomainError>;

    /// Stages whose results are all in but which were never settled: an
    /// unfinished (`pending` / `active`) group or round-robin stage of an
    /// in-progress tournament in which every bracket has matches, every
    /// match is settled (completed, forfeit or cancelled), no result is
    /// still under review and every Swiss bracket has generated its last
    /// round — and none of whose matches (or their result reviews) has been
    /// written since `idle_before`.
    ///
    /// Only stages that *can* be settled this way are listed: a round robin
    /// with nothing after it, a group stage whose next stage is still
    /// pending, or round-robin groups with nothing after them. And a stage
    /// the sweep already tried `max_attempts` times is left out until one of
    /// its matches changes (see [`Self::record_settlement_attempt`]); between
    /// attempts it waits for `idle_before` to pass the last one.
    ///
    /// Normally empty: the result that finishes a stage advances it. A row
    /// here means that settlement failed (or its process died) after the
    /// result was written; the lifecycle pass re-runs it.
    async fn list_settled_unfinished(
        &self,
        idle_before: DateTime<Utc>,
        max_attempts: i32,
        limit: i64,
    ) -> Result<Vec<TournamentStageId>, DomainError>;

    /// Record that the lifecycle sweep tried to settle this stage and it is
    /// still open. Returns the number of attempts made since the stage's
    /// matches last changed (the count restarts at 1 when a match was
    /// written after the previous attempt).
    async fn record_settlement_attempt(&self, id: TournamentStageId) -> Result<i32, DomainError>;

    /// Take over a `Completed` stage whose last write is older than
    /// `stale_before`, by bumping its `updated_at` — a compare-and-set on the
    /// timestamp. Returns `None` when the stage is not completed or was
    /// touched more recently (a live advancement still owns it).
    ///
    /// Used to re-drive a stage advancement whose claimer died between
    /// claiming the group stage and opening the next one.
    async fn reclaim_stale_completed(
        &self,
        id: TournamentStageId,
        stale_before: DateTime<Utc>,
    ) -> Result<Option<TournamentStage>, DomainError>;

    /// Flip two stages' statuses in a single transaction.
    ///
    /// Designed for the stage-advancement path in
    /// `ProgressionService::advance_to_next_stage`, where the old
    /// sequential pair — mark group stage Completed, then playoff
    /// stage Active — could fail between the two updates and leave
    /// the tournament with a finished group stage but no active
    /// playoff. Returns the two updated rows in (`from`, `to`) order.
    async fn transition_stages(
        &self,
        from_stage_id: TournamentStageId,
        from_status: StageStatus,
        to_stage_id: TournamentStageId,
        to_status: StageStatus,
    ) -> Result<(TournamentStage, TournamentStage), DomainError>;

    /// List all stages for a tournament (ordered by `stage_order`).
    async fn list_by_tournament(
        &self,
        tournament_id: TournamentId,
    ) -> Result<Vec<TournamentStage>, DomainError>;

    /// Get the next stage in order.
    async fn find_next_stage(
        &self,
        tournament_id: TournamentId,
        current_order: i32,
    ) -> Result<Option<TournamentStage>, DomainError>;

    /// Delete a stage.
    async fn delete(&self, id: TournamentStageId) -> Result<(), DomainError>;
}

/// Data for creating a tournament stage.
#[derive(Debug, Clone)]
pub struct CreateTournamentStage {
    pub tournament_id: TournamentId,
    pub name: String,
    pub stage_order: i32,
    pub format: StageFormat,
    pub format_settings: serde_json::Value,
    pub advancement_count: Option<i32>,
    pub advancement_rule: AdvancementRule,
    pub match_format: Option<MatchFormat>,
    pub map_veto_format: Option<String>,
    pub starts_at: Option<DateTime<Utc>>,
    pub ends_at: Option<DateTime<Utc>>,
}

/// Data for updating a tournament stage.
#[derive(Debug, Clone, Default)]
pub struct UpdateTournamentStage {
    pub name: Option<String>,
    pub format_settings: Option<serde_json::Value>,
    pub advancement_count: Option<i32>,
    pub advancement_rule: Option<AdvancementRule>,
    pub match_format: Option<MatchFormat>,
    pub map_veto_format: Option<String>,
    pub starts_at: Option<DateTime<Utc>>,
    pub ends_at: Option<DateTime<Utc>>,
}

// =============================================================================
// TOURNAMENT BRACKET REPOSITORY
// =============================================================================

/// Repository trait for tournament bracket operations.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait TournamentBracketRepository: Send + Sync {
    /// Find a bracket by ID.
    async fn find_by_id(
        &self,
        id: TournamentBracketId,
    ) -> Result<Option<TournamentBracket>, DomainError>;

    /// Create a new bracket.
    async fn create(
        &self,
        bracket: CreateTournamentBracket,
    ) -> Result<TournamentBracket, DomainError>;

    /// Update a bracket.
    async fn update(
        &self,
        id: TournamentBracketId,
        update: UpdateTournamentBracket,
    ) -> Result<TournamentBracket, DomainError>;

    /// Update bracket status.
    async fn update_status(
        &self,
        id: TournamentBracketId,
        status: BracketStatus,
    ) -> Result<TournamentBracket, DomainError>;

    /// Advance current round.
    async fn advance_round(
        &self,
        id: TournamentBracketId,
    ) -> Result<TournamentBracket, DomainError>;

    /// Compare-and-set `current_round` from `expected` to `next`.
    ///
    /// Returns `false` (and changes nothing) when the bracket's
    /// `current_round` is no longer `expected` — another writer moved it
    /// first. Used as the claim for generating a Swiss round, so two
    /// concurrent requests cannot both pair the same round.
    async fn compare_and_set_current_round(
        &self,
        id: TournamentBracketId,
        expected: i32,
        next: i32,
    ) -> Result<bool, DomainError>;

    /// List all brackets for a stage.
    async fn list_by_stage(
        &self,
        stage_id: TournamentStageId,
    ) -> Result<Vec<TournamentBracket>, DomainError>;

    /// List all brackets for a tournament.
    async fn list_by_tournament(
        &self,
        tournament_id: TournamentId,
    ) -> Result<Vec<TournamentBracket>, DomainError>;

    /// Delete a bracket.
    async fn delete(&self, id: TournamentBracketId) -> Result<(), DomainError>;
}

/// Data for creating a tournament bracket.
#[derive(Debug, Clone)]
pub struct CreateTournamentBracket {
    pub stage_id: TournamentStageId,
    pub tournament_id: TournamentId,
    pub name: String,
    pub bracket_type: BracketType,
    pub total_rounds: i32,
    pub group_number: Option<i32>,
}

/// Data for updating a tournament bracket.
#[derive(Debug, Clone, Default)]
pub struct UpdateTournamentBracket {
    pub name: Option<String>,
    pub total_rounds: Option<i32>,
    pub current_round: Option<i32>,
}

// =============================================================================
// TOURNAMENT REGISTRATION REPOSITORY
// =============================================================================

/// Repository trait for tournament registration operations.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait TournamentRegistrationRepository: Send + Sync {
    /// Find a registration by ID.
    async fn find_by_id(
        &self,
        id: TournamentRegistrationId,
    ) -> Result<Option<TournamentRegistration>, DomainError>;

    /// Find a registration for a team-season.
    async fn find_by_team_season(
        &self,
        tournament_id: TournamentId,
        team_season_id: LeagueTeamSeasonId,
    ) -> Result<Option<TournamentRegistration>, DomainError>;

    /// Find a registration for a player.
    async fn find_by_player(
        &self,
        tournament_id: TournamentId,
        player_id: PlayerId,
    ) -> Result<Option<TournamentRegistration>, DomainError>;

    /// Create a new registration.
    async fn create(
        &self,
        registration: CreateTournamentRegistration,
    ) -> Result<TournamentRegistration, DomainError>;

    /// Create a registration only if the tournament still has room,
    /// counting and inserting inside **one** transaction that holds a
    /// `SELECT ... FOR UPDATE` lock on the tournament row.
    ///
    /// Replaces the `count_registrations()` + `create()` pair in
    /// `TournamentService::register_team` / `register_player`. Those ran on
    /// two separate pool connections, so N concurrent registrations against
    /// a tournament with one free slot all saw the same pre-insert count and
    /// all succeeded — overflowing `max_participants` and breaking the
    /// seeding / bracket-generation assumptions built on it.
    ///
    /// Returns [`DomainError::TournamentFull`] when the tournament is at
    /// capacity. `withdrawn` / `disqualified` rows do not count, matching
    /// [`TournamentRepository::count_registrations`].
    ///
    /// `replace_terminal` optionally names a terminal (withdrawn /
    /// disqualified / rejected) registration to delete inside the same
    /// transaction, so re-registration after a withdrawal cannot lose its
    /// slot to a racer between the delete and the insert.
    async fn create_with_capacity_check(
        &self,
        registration: CreateTournamentRegistration,
        replace_terminal: Option<TournamentRegistrationId>,
    ) -> Result<TournamentRegistration, DomainError>;

    /// Set a registration's status only if the tournament still has room
    /// for it, under the same tournament-row lock as
    /// [`Self::create_with_capacity_check`].
    ///
    /// Used by admin approval of a pending registration, which had the same
    /// count-then-write race.
    async fn update_status_with_capacity_check(
        &self,
        id: TournamentRegistrationId,
        status: TournamentRegistrationStatus,
    ) -> Result<TournamentRegistration, DomainError>;

    /// Update a registration.
    async fn update(
        &self,
        id: TournamentRegistrationId,
        update: UpdateTournamentRegistration,
    ) -> Result<TournamentRegistration, DomainError>;

    /// Update registration status.
    async fn update_status(
        &self,
        id: TournamentRegistrationId,
        status: TournamentRegistrationStatus,
    ) -> Result<TournamentRegistration, DomainError>;

    /// Check in a participant.
    async fn check_in(
        &self,
        id: TournamentRegistrationId,
        checked_in_by: UserId,
    ) -> Result<TournamentRegistration, DomainError>;

    /// Update seed.
    async fn update_seed(
        &self,
        id: TournamentRegistrationId,
        seed: i32,
    ) -> Result<TournamentRegistration, DomainError>;

    /// Withdraw a registration.
    async fn withdraw(
        &self,
        id: TournamentRegistrationId,
    ) -> Result<TournamentRegistration, DomainError>;

    /// List all registrations for a tournament.
    async fn list_by_tournament(
        &self,
        tournament_id: TournamentId,
        status_filter: Option<TournamentRegistrationStatus>,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<TournamentRegistration>, i64), DomainError>;

    /// List EVERY registration matching the filter, paging to exhaustion.
    ///
    /// Call sites that mean "all of them" — Swiss pairing, seeding,
    /// no-show processing — must use this, never a single page with a
    /// "reasonable limit": a capped page silently drops every participant
    /// past the cap, and each of those sites turned that into data loss
    /// (P-186/P-187/P-188 — a participant past row 1000 was dropped from
    /// the pairing, never seeded, never marked no-show).
    async fn list_all_by_tournament(
        &self,
        tournament_id: TournamentId,
        status_filter: Option<TournamentRegistrationStatus>,
    ) -> Result<Vec<TournamentRegistration>, DomainError> {
        const PAGE: i64 = 500;
        let mut all = Vec::new();
        let mut offset = 0;
        loop {
            let (page, _total) = self
                .list_by_tournament(tournament_id, status_filter, PAGE, offset)
                .await?;
            let fetched = page.len() as i64;
            all.extend(page);
            if fetched < PAGE {
                return Ok(all);
            }
            offset += PAGE;
        }
    }

    /// List checked-in registrations (for bracket generation).
    async fn list_checked_in(
        &self,
        tournament_id: TournamentId,
    ) -> Result<Vec<TournamentRegistration>, DomainError>;

    /// List seeded participants (ordered by seed).
    async fn list_seeded(
        &self,
        tournament_id: TournamentId,
    ) -> Result<Vec<TournamentRegistration>, DomainError>;

    /// Count registrations by status.
    async fn count_by_status(
        &self,
        tournament_id: TournamentId,
        status: TournamentRegistrationStatus,
    ) -> Result<i64, DomainError>;

    /// Count registrations for every status present, in one query.
    ///
    /// Backs the tournament page's participant and pending-approval counts.
    /// Those were previously `page.length` of a 20-row page of the
    /// registrations list, so a 128-player event reported 20 participants and
    /// (with everyone awaiting approval) exactly 20 pending — numbers that
    /// were wrong in a way nobody could see (P-167). Statuses with no rows are
    /// simply absent from the result.
    async fn count_all_by_status(
        &self,
        tournament_id: TournamentId,
    ) -> Result<Vec<(TournamentRegistrationStatus, i64)>, DomainError>;

    /// Bulk update seeds.
    async fn bulk_update_seeds(
        &self,
        seeds: Vec<(TournamentRegistrationId, i32)>,
    ) -> Result<(), DomainError>;

    /// Clear all seeds for a tournament.
    async fn clear_seeds(&self, tournament_id: TournamentId) -> Result<(), DomainError>;

    /// Delete a registration.
    async fn delete(&self, id: TournamentRegistrationId) -> Result<(), DomainError>;
}

// =============================================================================
// TOURNAMENT INVITATION REPOSITORY
// =============================================================================

/// Repository trait for the invite list behind
/// [`RegistrationType::InviteOnly`](portal_core::types::RegistrationType::InviteOnly).
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait TournamentInvitationRepository: Send + Sync {
    /// Find an invitation by ID.
    async fn find_by_id(
        &self,
        id: TournamentInvitationId,
    ) -> Result<Option<TournamentInvitation>, DomainError>;

    /// Find the live (non-revoked) invitation for a user, if any.
    async fn find_for_user(
        &self,
        tournament_id: TournamentId,
        user_id: UserId,
    ) -> Result<Option<TournamentInvitation>, DomainError>;

    /// Find the live (non-revoked) invitation for a team-season, if any.
    async fn find_for_team_season(
        &self,
        tournament_id: TournamentId,
        team_season_id: LeagueTeamSeasonId,
    ) -> Result<Option<TournamentInvitation>, DomainError>;

    /// List every invitation for a tournament, newest first.
    async fn list_by_tournament(
        &self,
        tournament_id: TournamentId,
    ) -> Result<Vec<TournamentInvitation>, DomainError>;

    /// Create an invitation.
    ///
    /// Returns [`DomainError::Conflict`] if a live invitation for the same
    /// target already exists (enforced by a partial unique index).
    async fn create(
        &self,
        invitation: CreateTournamentInvitation,
    ) -> Result<TournamentInvitation, DomainError>;

    /// Mark an invitation accepted (consumed by a registration).
    async fn mark_accepted(
        &self,
        id: TournamentInvitationId,
    ) -> Result<TournamentInvitation, DomainError>;

    /// Revoke an invitation.
    async fn revoke(&self, id: TournamentInvitationId)
    -> Result<TournamentInvitation, DomainError>;
}

/// Data for creating a tournament invitation.
///
/// Exactly one of `user_id` / `team_season_id` must be set; the DB enforces
/// this with a `num_nonnulls(...) = 1` check constraint.
#[derive(Debug, Clone)]
pub struct CreateTournamentInvitation {
    pub tournament_id: TournamentId,
    pub user_id: Option<UserId>,
    pub team_season_id: Option<LeagueTeamSeasonId>,
    pub message: Option<String>,
    pub invited_by: UserId,
}

/// Data for creating a tournament registration.
#[derive(Debug, Clone)]
pub struct CreateTournamentRegistration {
    pub tournament_id: TournamentId,
    pub team_season_id: Option<LeagueTeamSeasonId>,
    pub player_id: Option<PlayerId>,
    pub adhoc_team_id: Option<uuid::Uuid>,
    pub participant_name: String,
    pub participant_logo_url: Option<String>,
    pub registered_by: UserId,
    pub seed_rating: Option<i32>,
    /// Status the row is inserted with.
    ///
    /// Derived from the tournament's `registration_type` by
    /// [`initial_registration_status`](crate::services::tournament::initial_registration_status):
    /// `Open` tournaments auto-approve, everything else lands `Pending`.
    /// Persisted by the insert rather than left to the column default so
    /// the caller's decision is the one that sticks.
    pub status: TournamentRegistrationStatus,
}

/// Data for updating a tournament registration.
#[derive(Debug, Clone, Default)]
pub struct UpdateTournamentRegistration {
    pub participant_name: Option<String>,
    pub participant_logo_url: Option<String>,
    pub seed: Option<i32>,
    pub seed_rating: Option<i32>,
    pub admin_notes: Option<String>,
}

// =============================================================================
// TOURNAMENT MATCH REPOSITORY
// =============================================================================

/// Repository trait for tournament match operations.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait TournamentMatchRepository: Send + Sync {
    /// Find a match by ID.
    async fn find_by_id(
        &self,
        id: TournamentMatchId,
    ) -> Result<Option<TournamentMatch>, DomainError>;

    /// Find a match by bracket position.
    async fn find_by_position(
        &self,
        bracket_id: TournamentBracketId,
        position: &str,
    ) -> Result<Option<TournamentMatch>, DomainError>;

    /// Create a new match.
    async fn create(&self, match_: CreateTournamentMatch) -> Result<TournamentMatch, DomainError>;

    /// Update a match.
    async fn update(
        &self,
        id: TournamentMatchId,
        update: UpdateTournamentMatch,
    ) -> Result<TournamentMatch, DomainError>;

    /// Update match status.
    async fn update_status(
        &self,
        id: TournamentMatchId,
        status: TournamentMatchStatus,
    ) -> Result<TournamentMatch, DomainError>;

    /// Set whether the match requires a map veto before play.
    ///
    /// Flipped on when a veto session is created for the match — nothing at
    /// bracket-generation time sets it, so this is the only writer.
    async fn set_veto_required(
        &self,
        id: TournamentMatchId,
        veto_required: bool,
    ) -> Result<TournamentMatch, DomainError>;

    /// Cross-tournament query: matches in `scheduled` status whose
    /// `scheduled_at` is at or before `before`.
    ///
    /// Feeds the lifecycle automation loop that opens check-in windows.
    async fn list_scheduled_due(
        &self,
        before: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<TournamentMatch>, DomainError>;

    /// What surrounds a candidate time for a match: the unfinished matches
    /// of its tournament that already have a time within the team-clash
    /// window, and whether the tournament shares a single game server.
    ///
    /// The default (nothing around, no shared server) keeps test doubles
    /// that do not model scheduling valid.
    async fn schedule_context(
        &self,
        match_id: TournamentMatchId,
        candidate: DateTime<Utc>,
    ) -> Result<crate::services::tournament::schedule_clash::ScheduleContext, DomainError> {
        let _ = (match_id, candidate);
        Ok(crate::services::tournament::schedule_clash::ScheduleContext::default())
    }

    /// Cross-tournament query: matches in `checking_in` status whose
    /// `check_in_deadline` has passed.
    ///
    /// Feeds the lifecycle automation loop that processes no-shows.
    async fn list_checkin_expired(
        &self,
        now: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<TournamentMatch>, DomainError>;

    /// Cross-tournament repair query: matches stuck in `checking_in` with no
    /// `check_in_deadline` at all.
    ///
    /// Such a row is a partially opened check-in window (the status write
    /// landed, the deadline write did not). It is invisible to both
    /// `list_scheduled_due` (status is no longer `scheduled`) and
    /// `list_checkin_expired` (the deadline is NULL), so without this query
    /// the match is stranded forever. Feeds the lifecycle repair pass.
    async fn list_checkin_missing_deadline(
        &self,
        limit: i64,
    ) -> Result<Vec<TournamentMatch>, DomainError>;

    /// Matches in `checking_in` that are not veto-gated. Most simply have no
    /// veto; the lifecycle pass re-tries veto setup for the rest, whose
    /// one-shot setup when the window opened failed.
    async fn list_checking_in_without_veto(
        &self,
        limit: i64,
    ) -> Result<Vec<TournamentMatch>, DomainError>;

    /// Set the check-in deadline for a match.
    ///
    /// Written when the automation loop opens the check-in window; nothing
    /// else sets it.
    async fn set_check_in_deadline(
        &self,
        id: TournamentMatchId,
        deadline: DateTime<Utc>,
    ) -> Result<TournamentMatch, DomainError>;

    /// Transition every match in `ids` from Pending → Ready in one
    /// statement.
    ///
    /// Designed for the progression-service path that flips newly-
    /// populated matches to Ready after a round advances. The old
    /// per-id loop meant a failure on match N left matches 1..N-1
    /// Ready and the rest Pending — visually inconsistent and the
    /// bracket would stall on the first unreferenced match. Uses a
    /// single `UPDATE ... WHERE id = ANY($1) AND status = 'pending'`
    /// so the set transition is atomic; returns the number of rows
    /// that actually flipped (matches that had already advanced or
    /// been forfeited are silently skipped).
    async fn mark_pending_as_ready_bulk(
        &self,
        ids: &[TournamentMatchId],
    ) -> Result<u64, DomainError>;

    /// Assign a participant to a match slot.
    async fn assign_participant(
        &self,
        id: TournamentMatchId,
        slot: ParticipantSlot,
        registration_id: TournamentRegistrationId,
        name: String,
        logo_url: Option<String>,
        seed: Option<i32>,
    ) -> Result<TournamentMatch, DomainError>;

    /// Clear a participant slot — the inverse of [`Self::assign_participant`].
    ///
    /// P-83: reverting progression on an elimination bracket needs to take the
    /// advanced participant back OUT of the downstream match. Without this the
    /// revert could only clear the source match's own result, so the winner
    /// stayed seeded in the next round while the UI reported the revert had
    /// rolled the pairings back.
    async fn clear_participant(
        &self,
        id: TournamentMatchId,
        slot: ParticipantSlot,
    ) -> Result<TournamentMatch, DomainError>;

    /// Submit match result.
    async fn submit_result(
        &self,
        id: TournamentMatchId,
        participant1_score: i32,
        participant2_score: i32,
        winner_id: TournamentRegistrationId,
        loser_id: TournamentRegistrationId,
    ) -> Result<TournamentMatch, DomainError>;

    /// Overwrite an already-recorded result **and** append the audit row that
    /// records the change, in one transaction.
    ///
    /// P-72: a confirmed-but-wrong score used to be permanently uncorrectable
    /// — the only score-writing admin path (`resolve/adjusted`) requires a
    /// dispute to exist, so a result nobody disputed could never be repaired.
    ///
    /// The audit row is not optional and not a separate call: the two writes
    /// share a transaction, so there is no ordering in which an override lands
    /// without its record, or a record lands without its override. That is the
    /// whole reason this is a repository method rather than "call
    /// `submit_result`, then call `EntityChangeRepository::create`".
    async fn override_result_audited(
        &self,
        id: TournamentMatchId,
        participant1_score: i32,
        participant2_score: i32,
        winner_id: TournamentRegistrationId,
        loser_id: TournamentRegistrationId,
        audit: crate::repositories::CreateEntityChange,
    ) -> Result<TournamentMatch, DomainError>;

    /// Clear a recorded result: drop `winner_registration_id`,
    /// `loser_registration_id` and `completed_at`, leaving the scores in
    /// place for audit.
    ///
    /// Standings are derived from the completed match rows that carry a
    /// winner, so "reverting" a result means removing it from that source —
    /// subtracting deltas is no longer meaningful (and was never idempotent).
    /// Calling this on a match with no recorded result is a no-op.
    ///
    /// A match whose result was decided (`completed` / `forfeit`) moves back
    /// to `awaiting_result`, so it no longer counts as finished for bracket
    /// completion and its captains can report it again. A played result's
    /// scores stay on the row (the reapply path re-records a winner over
    /// them); a forfeit's synthetic walkover score is reset to 0–0 and its
    /// forfeit record is marked superseded (kept for audit, no longer
    /// active), so the reopened match can be forfeited again or played.
    /// A decided match's unfinished `match_completion` sagas are marked
    /// `compensated` (none may re-record the reverted result), and so is a
    /// forfeit's completed one, so settlement progresses the next result
    /// recorded on it. A played result's completed saga is kept, so its
    /// player stats are never counted a second time.
    async fn clear_result(&self, id: TournamentMatchId) -> Result<TournamentMatch, DomainError>;

    /// Record the maps-won tally of a series still being played
    /// (`participant1_score`/`participant2_score`) WITHOUT deciding it: no
    /// winner, no status change. Only applies while the match is undecided
    /// and in play (`pick_ban`/`in_progress`); returns whether a row changed.
    /// The final result is still written by result settlement.
    async fn set_series_progress(
        &self,
        id: TournamentMatchId,
        participant1_maps: i32,
        participant2_maps: i32,
    ) -> Result<bool, DomainError>;

    /// Schedule a match.
    async fn schedule(
        &self,
        id: TournamentMatchId,
        scheduled_at: DateTime<Utc>,
    ) -> Result<TournamentMatch, DomainError>;

    /// Start a match.
    async fn start(&self, id: TournamentMatchId) -> Result<TournamentMatch, DomainError>;

    /// Record a participant check-in.
    async fn check_in_participant(
        &self,
        id: TournamentMatchId,
        slot: ParticipantSlot,
        checked_in_by: UserId,
    ) -> Result<TournamentMatch, DomainError>;

    /// Complete a match.
    async fn complete(&self, id: TournamentMatchId) -> Result<TournamentMatch, DomainError>;

    /// Forfeit a match: record the walkover winner/loser and the walkover
    /// series score (`winner_score` lands in the winner's participant slot),
    /// and move the match to `forfeit`.
    ///
    /// The write is guarded on the match still being forfeitable
    /// (`TournamentMatchStatus::can_forfeit_administratively`): of two
    /// concurrent forfeits exactly one wins and the other gets
    /// `DomainError::Conflict`. In the same transaction every pending result
    /// claim on the match is superseded, so a claim filed before the forfeit
    /// can never be confirmed over it.
    async fn forfeit(
        &self,
        id: TournamentMatchId,
        winner_id: TournamentRegistrationId,
        loser_id: TournamentRegistrationId,
        winner_score: i32,
        loser_score: i32,
    ) -> Result<TournamentMatch, DomainError>;

    /// Whether any `completed` match in the bracket has its result under
    /// review: a result review in a pending status (awaiting captain
    /// acknowledgment or an admin decision) attached to the match's latest
    /// result claim.
    ///
    /// Such a match is settled as far as its row goes, but its result is not
    /// final — the review may still be rejected, which reopens the match — so
    /// nothing that is decided from "the whole bracket is in" (seeding the
    /// next stage, declaring the bracket finished) may count it yet. A review
    /// left behind by an earlier claim (one that predates a rematch and the
    /// replayed result's own claim) does not count.
    async fn any_result_under_review_in_bracket(
        &self,
        bracket_id: TournamentBracketId,
    ) -> Result<bool, DomainError>;

    /// [`Self::any_result_under_review_in_bracket`] for a single match.
    async fn has_result_under_review(&self, id: TournamentMatchId) -> Result<bool, DomainError>;

    /// Call a match off with no winner (double forfeit): move it to
    /// `cancelled` and supersede its pending result claims, in one
    /// transaction. Guarded on the match not being terminal already —
    /// `DomainError::Conflict` if a result (or another forfeit) got there
    /// first.
    async fn cancel_without_result(
        &self,
        id: TournamentMatchId,
    ) -> Result<TournamentMatch, DomainError>;

    /// File a dispute.
    async fn file_dispute(
        &self,
        id: TournamentMatchId,
        reason: String,
    ) -> Result<TournamentMatch, DomainError>;

    /// Resolve a dispute.
    async fn resolve_dispute(
        &self,
        id: TournamentMatchId,
        resolved_by: UserId,
        resolution: String,
    ) -> Result<TournamentMatch, DomainError>;

    /// List all matches for a bracket.
    async fn list_by_bracket(
        &self,
        bracket_id: TournamentBracketId,
    ) -> Result<Vec<TournamentMatch>, DomainError>;

    /// List all matches for a stage.
    async fn list_by_stage(
        &self,
        stage_id: TournamentStageId,
    ) -> Result<Vec<TournamentMatch>, DomainError>;

    /// List all matches for a tournament.
    async fn list_by_tournament(
        &self,
        tournament_id: TournamentId,
    ) -> Result<Vec<TournamentMatch>, DomainError>;

    /// List matches for a round.
    async fn list_by_round(
        &self,
        bracket_id: TournamentBracketId,
        round: i32,
    ) -> Result<Vec<TournamentMatch>, DomainError>;

    /// List matches by status.
    async fn list_by_status(
        &self,
        tournament_id: TournamentId,
        status: TournamentMatchStatus,
    ) -> Result<Vec<TournamentMatch>, DomainError>;

    /// List matches for a participant.
    async fn list_by_participant(
        &self,
        registration_id: TournamentRegistrationId,
    ) -> Result<Vec<TournamentMatch>, DomainError>;

    /// List matches for a player across all tournaments.
    ///
    /// Finds matches where the player is a participant via either direct solo
    /// registration or team registration (through `league_team_members`).
    async fn list_by_player(
        &self,
        player_id: PlayerId,
        status: Option<TournamentMatchStatus>,
        tournament_id: Option<TournamentId>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<TournamentMatch>, DomainError>;

    /// List upcoming scheduled matches.
    async fn list_upcoming(
        &self,
        tournament_id: TournamentId,
        limit: i64,
    ) -> Result<Vec<TournamentMatch>, DomainError>;

    /// Bulk create matches (for bracket generation).
    async fn bulk_create(
        &self,
        matches: Vec<CreateTournamentMatch>,
    ) -> Result<Vec<TournamentMatch>, DomainError>;

    /// Delete a match.
    async fn delete(&self, id: TournamentMatchId) -> Result<(), DomainError>;

    /// Delete all matches for a bracket (for regeneration).
    async fn delete_by_bracket(&self, bracket_id: TournamentBracketId) -> Result<(), DomainError>;

    /// Set progression links on a match (winner_progresses_to / loser_progresses_to).
    async fn set_progression_links(
        &self,
        id: TournamentMatchId,
        winner_progresses_to: Option<TournamentMatchId>,
        loser_progresses_to: Option<TournamentMatchId>,
    ) -> Result<(), DomainError>;

    /// List candidate matches for demo auto-linking.
    ///
    /// Returns matches (with both registrations present) for the given game
    /// whose `scheduled_at` lies within `window_hours` of `match_date`. When
    /// `scheduled_at` is null, the match qualifies if `match_date` falls
    /// inside the tournament's running window (start .. completion, padded by
    /// `window_hours`); matches whose tournament has no start time are
    /// skipped. Each candidate carries the Steam IDs of its participants —
    /// the registration's player for individual entries, the active team
    /// members for team entries — so the caller can score overlap in a
    /// single round trip.
    async fn list_auto_link_candidates(
        &self,
        game_id: GameId,
        match_date: DateTime<Utc>,
        window_hours: i64,
        limit: i64,
    ) -> Result<Vec<MatchLinkCandidate>, DomainError>;
}

/// A candidate tournament match for demo auto-linking.
#[derive(Debug, Clone)]
pub struct MatchLinkCandidate {
    /// The candidate match.
    pub match_id: TournamentMatchId,
    /// The tournament the match belongs to.
    pub tournament_id: TournamentId,
    /// The tournament's league, if any.
    pub league_id: Option<LeagueId>,
    /// Steam IDs (steam64 as strings) of the match participants.
    pub steam_ids: Vec<String>,
}

/// Participant slot (1 or 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParticipantSlot {
    One,
    Two,
}

/// Data for creating a tournament match.
#[derive(Debug, Clone)]
pub struct CreateTournamentMatch {
    pub bracket_id: TournamentBracketId,
    pub stage_id: TournamentStageId,
    pub tournament_id: TournamentId,
    pub round: i32,
    pub match_number: i32,
    pub bracket_position: String,
    pub participant1_registration_id: Option<TournamentRegistrationId>,
    pub participant2_registration_id: Option<TournamentRegistrationId>,
    pub participant1_name: Option<String>,
    pub participant1_logo_url: Option<String>,
    pub participant1_seed: Option<i32>,
    pub participant2_name: Option<String>,
    pub participant2_logo_url: Option<String>,
    pub participant2_seed: Option<i32>,
    pub participant1_source: Option<MatchParticipantSource>,
    pub participant2_source: Option<MatchParticipantSource>,
    pub match_format: MatchFormat,
    pub maps_required: i32,
    pub winner_progresses_to: Option<TournamentMatchId>,
    pub loser_progresses_to: Option<TournamentMatchId>,
}

/// Data for updating a tournament match.
#[derive(Debug, Clone, Default)]
pub struct UpdateTournamentMatch {
    pub scheduled_at: Option<DateTime<Utc>>,
    pub schedule_deadline: Option<DateTime<Utc>>,
    pub stream_url: Option<String>,
    pub vod_url: Option<String>,
}

// =============================================================================
// TOURNAMENT MATCH GAME REPOSITORY
// =============================================================================

/// Repository trait for tournament match game operations.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait TournamentMatchGameRepository: Send + Sync {
    /// Find a game by ID.
    async fn find_by_id(
        &self,
        id: TournamentMatchGameId,
    ) -> Result<Option<TournamentMatchGame>, DomainError>;

    /// Find a game by match and game number.
    async fn find_by_number(
        &self,
        match_id: TournamentMatchId,
        game_number: i32,
    ) -> Result<Option<TournamentMatchGame>, DomainError>;

    /// Create a new game.
    async fn create(
        &self,
        game: CreateTournamentMatchGame,
    ) -> Result<TournamentMatchGame, DomainError>;

    /// Update a game.
    async fn update(
        &self,
        id: TournamentMatchGameId,
        update: UpdateTournamentMatchGame,
    ) -> Result<TournamentMatchGame, DomainError>;

    /// Update game status.
    async fn update_status(
        &self,
        id: TournamentMatchGameId,
        status: GameStatus,
    ) -> Result<TournamentMatchGame, DomainError>;

    /// Set map for a game.
    async fn set_map(
        &self,
        id: TournamentMatchGameId,
        map_id: String,
        picked_by: Option<TournamentRegistrationId>,
    ) -> Result<TournamentMatchGame, DomainError>;

    /// Submit game result.
    async fn submit_result(
        &self,
        id: TournamentMatchGameId,
        participant1_score: i32,
        participant2_score: i32,
        winner_id: TournamentRegistrationId,
        duration_seconds: Option<i32>,
        game_data: Option<serde_json::Value>,
    ) -> Result<TournamentMatchGame, DomainError>;

    /// Start a game.
    async fn start(&self, id: TournamentMatchGameId) -> Result<TournamentMatchGame, DomainError>;

    /// List all games for a match.
    async fn list_by_match(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Vec<TournamentMatchGame>, DomainError>;

    /// Count completed games for a match.
    async fn count_completed(&self, match_id: TournamentMatchId) -> Result<i64, DomainError>;

    /// Create games for a match (based on format).
    async fn create_for_match(
        &self,
        match_id: TournamentMatchId,
        maps_required: i32,
    ) -> Result<Vec<TournamentMatchGame>, DomainError>;

    /// Delete a game.
    async fn delete(&self, id: TournamentMatchGameId) -> Result<(), DomainError>;

    /// Delete all games for a match.
    async fn delete_by_match(&self, match_id: TournamentMatchId) -> Result<(), DomainError>;
}

/// Data for creating a tournament match game.
#[derive(Debug, Clone)]
pub struct CreateTournamentMatchGame {
    pub match_id: TournamentMatchId,
    pub game_number: i32,
    pub map_id: Option<String>,
}

/// Data for updating a tournament match game.
#[derive(Debug, Clone, Default)]
pub struct UpdateTournamentMatchGame {
    pub map_id: Option<String>,
    pub map_picked_by: Option<TournamentRegistrationId>,
    pub side_selection_by: Option<TournamentRegistrationId>,
    pub game_data: Option<serde_json::Value>,
}

// =============================================================================
// TOURNAMENT STANDINGS REPOSITORY
// =============================================================================

/// Repository trait for tournament standings (round robin/swiss).
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait TournamentStandingsRepository: Send + Sync {
    /// Find standings by bracket and registration.
    async fn find(
        &self,
        bracket_id: TournamentBracketId,
        registration_id: TournamentRegistrationId,
    ) -> Result<Option<TournamentStanding>, DomainError>;

    /// Create standings entry.
    async fn create(
        &self,
        standing: CreateTournamentStanding,
    ) -> Result<TournamentStanding, DomainError>;

    /// Recompute every standing in a bracket from its source of truth and
    /// re-rank, atomically.
    ///
    /// This replaces the old delta pair (`update_after_match` /
    /// `revert_after_match`). Those were accumulative — `points = points +
    /// $8` — so every path that could fire twice for the same match
    /// double-counted it, and a second revert drove the columns negative.
    ///
    /// The source of truth is:
    /// * the bracket's **completed** `tournament_matches` rows that carry
    ///   both a winner and a loser (3 points for the winner, 0 for the
    ///   loser, game wins/losses taken from the participant slot the winner
    ///   occupies), plus
    /// * the bracket's recorded **byes** (see [`Self::record_bye`]), which
    ///   have no match row to derive from.
    ///
    /// Because the result is a pure function of those rows, calling this any
    /// number of times converges instead of drifting.
    async fn recompute_bracket(
        &self,
        bracket_id: TournamentBracketId,
    ) -> Result<Vec<TournamentStanding>, DomainError>;

    /// Record a Swiss bye for `registration_id` in `round`.
    ///
    /// Idempotent: re-recording the same (bracket, registration, round)
    /// is a no-op. Byes are not represented as match rows, so without this
    /// the recompute would have nothing to derive their points from.
    async fn record_bye(
        &self,
        bracket_id: TournamentBracketId,
        registration_id: TournamentRegistrationId,
        round: i32,
    ) -> Result<(), DomainError>;

    /// Recalculate positions for a bracket.
    async fn recalculate_positions(
        &self,
        bracket_id: TournamentBracketId,
    ) -> Result<Vec<TournamentStanding>, DomainError>;

    /// List standings for a bracket (ordered by position).
    async fn list_by_bracket(
        &self,
        bracket_id: TournamentBracketId,
    ) -> Result<Vec<TournamentStanding>, DomainError>;

    /// Bulk create standings (for initialization).
    async fn bulk_create(
        &self,
        standings: Vec<CreateTournamentStanding>,
    ) -> Result<Vec<TournamentStanding>, DomainError>;
}

/// Data for creating tournament standings.
#[derive(Debug, Clone)]
pub struct CreateTournamentStanding {
    pub bracket_id: TournamentBracketId,
    pub registration_id: TournamentRegistrationId,
    pub position: i32,
}

// =============================================================================
// TOURNAMENT MAP POOL REPOSITORY
// =============================================================================

/// Repository trait for tournament map pool operations.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait TournamentMapPoolRepository: Send + Sync {
    /// Find a map pool by ID.
    async fn find_by_id(
        &self,
        id: TournamentMapPoolId,
    ) -> Result<Option<TournamentMapPool>, DomainError>;

    /// Find the map pool for a tournament (default pool).
    async fn find_by_tournament(
        &self,
        tournament_id: TournamentId,
    ) -> Result<Option<TournamentMapPool>, DomainError>;

    /// Find the map pool for a specific stage.
    async fn find_by_stage(
        &self,
        stage_id: TournamentStageId,
    ) -> Result<Option<TournamentMapPool>, DomainError>;

    /// Get effective map pool for a stage (stage-specific or tournament default).
    async fn get_effective(
        &self,
        tournament_id: TournamentId,
        stage_id: Option<TournamentStageId>,
    ) -> Result<Option<TournamentMapPool>, DomainError>;

    /// Create or update map pool.
    async fn upsert(&self, pool: UpsertTournamentMapPool)
    -> Result<TournamentMapPool, DomainError>;

    /// Delete a map pool.
    async fn delete(&self, id: TournamentMapPoolId) -> Result<(), DomainError>;
}

/// Data for upserting a tournament map pool.
#[derive(Debug, Clone)]
pub struct UpsertTournamentMapPool {
    pub tournament_id: TournamentId,
    pub stage_id: Option<TournamentStageId>,
    pub maps: Vec<String>,
    pub veto_format_id: Option<String>,
}

// =============================================================================
// VETO SESSION REPOSITORY
// =============================================================================

use crate::entities::veto::{VetoAction, VetoActionType, VetoSession, VetoStatus};
use portal_core::{VetoActionId, VetoSessionId};

/// Repository trait for veto session operations.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait VetoSessionRepository: Send + Sync {
    /// Find a veto session by ID.
    async fn find_by_id(&self, id: VetoSessionId) -> Result<Option<VetoSession>, DomainError>;

    /// Find a veto session by match ID.
    async fn find_by_match(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Option<VetoSession>, DomainError>;

    /// Create a new veto session.
    async fn create(&self, session: CreateVetoSession) -> Result<VetoSession, DomainError>;

    /// Update a veto session.
    async fn update(
        &self,
        id: VetoSessionId,
        update: UpdateVetoSession,
    ) -> Result<VetoSession, DomainError>;

    /// Update veto session status.
    async fn update_status(
        &self,
        id: VetoSessionId,
        status: VetoStatus,
    ) -> Result<VetoSession, DomainError>;

    /// Find sessions with expired action deadlines.
    async fn find_timed_out(&self) -> Result<Vec<VetoSession>, DomainError>;

    /// List sessions in one status. The lifecycle pass uses it to start
    /// pending sessions whose match has reached pick/ban and to flip coin
    /// flips nobody has flipped.
    async fn find_by_status(&self, status: VetoStatus) -> Result<Vec<VetoSession>, DomainError>;

    /// Delete a veto session.
    async fn delete(&self, id: VetoSessionId) -> Result<(), DomainError>;
}

/// Data for creating a veto session.
#[derive(Debug, Clone)]
pub struct CreateVetoSession {
    pub match_id: TournamentMatchId,
    pub veto_format_id: String,
    pub map_pool: Vec<String>,
    pub timeout_seconds: u32,
    pub side_selection_mode: crate::entities::veto::SideSelectionMode,
}

/// Data for updating a veto session.
#[derive(Debug, Clone, Default)]
pub struct UpdateVetoSession {
    pub first_action_registration_id: Option<TournamentRegistrationId>,
    pub coin_flip_winner_registration_id: Option<TournamentRegistrationId>,
    pub current_action_number: Option<u32>,
    pub current_team_turn: Option<Option<TournamentRegistrationId>>,
    pub remaining_maps: Option<Vec<String>>,
    pub selected_maps: Option<Vec<String>>,
    pub status: Option<VetoStatus>,
    pub action_deadline: Option<Option<DateTime<Utc>>>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    /// Apply only while no coin-flip winner is recorded. Two racing flips
    /// each picked (and broadcast) their own winner; now the second finds
    /// nothing to update and gets [`DomainError::Conflict`].
    pub only_if_no_coin_flip: bool,
    /// Apply only while the session is still on this action number: a
    /// player's action racing the timeout's auto-action for the same turn
    /// used to write both outcomes from stale snapshots.
    pub only_if_action_number: Option<u32>,
}

// =============================================================================
// VETO ACTION REPOSITORY
// =============================================================================

/// Repository trait for veto action operations.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait VetoActionRepository: Send + Sync {
    /// Find a veto action by ID.
    async fn find_by_id(&self, id: VetoActionId) -> Result<Option<VetoAction>, DomainError>;

    /// Find a veto action by session and action number.
    async fn find_by_session_and_number(
        &self,
        session_id: VetoSessionId,
        action_number: u32,
    ) -> Result<Option<VetoAction>, DomainError>;

    /// List all actions for a session (ordered by action number).
    async fn list_by_session(
        &self,
        session_id: VetoSessionId,
    ) -> Result<Vec<VetoAction>, DomainError>;

    /// Create a new veto action.
    async fn create(&self, action: CreateVetoAction) -> Result<VetoAction, DomainError>;

    /// Update side selection for an action.
    async fn update_side_selection(
        &self,
        id: VetoActionId,
        side: String,
        selected_by: TournamentRegistrationId,
    ) -> Result<VetoAction, DomainError>;
}

/// Data for creating a veto action.
#[derive(Debug, Clone)]
pub struct CreateVetoAction {
    pub session_id: VetoSessionId,
    pub action_number: u32,
    pub action_type: VetoActionType,
    pub map_id: String,
    pub performed_by_registration_id: Option<TournamentRegistrationId>,
    pub performed_by_user_id: Option<UserId>,
    pub was_auto_action: bool,
    pub auto_action_reason: Option<String>,
}

// =============================================================================
// RESULT CLAIM REPOSITORY
// =============================================================================

use crate::entities::result_claim::{ClaimStatus, GameResult, ResultClaim};
use portal_core::{EvidenceId, ResultClaimId};

/// Repository trait for result claim operations.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait ResultClaimRepository: Send + Sync {
    /// Find a result claim by ID.
    async fn find_by_id(&self, id: ResultClaimId) -> Result<Option<ResultClaim>, DomainError>;

    /// Find the authoritative claim for a match.
    ///
    /// The pending claim while one is open (it is awaiting confirmation or
    /// dispute), otherwise the confirmed claim that settled the series.
    /// `None` when the match has neither — e.g. it was never claimed, or the
    /// only claims are disputed/superseded/cancelled.
    async fn find_current_by_match(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Option<ResultClaim>, DomainError>;

    /// List all claims for a match (ordered by created_at desc).
    async fn list_by_match(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Vec<ResultClaim>, DomainError>;

    /// Create a new result claim.
    async fn create(&self, claim: CreateResultClaim) -> Result<ResultClaim, DomainError>;

    /// Update a result claim.
    async fn update(
        &self,
        id: ResultClaimId,
        update: UpdateResultClaim,
    ) -> Result<ResultClaim, DomainError>;

    /// Update result claim status.
    ///
    /// Guarded transition: only a claim that is currently `pending` can
    /// move (dispute/cancel/supersede all act on pending claims).
    /// Returns [`DomainError::Conflict`] when the claim was already
    /// resolved by a concurrent confirm/dispute/cancel.
    async fn update_status(
        &self,
        id: ResultClaimId,
        status: ClaimStatus,
    ) -> Result<ResultClaim, DomainError>;

    /// Confirm a result claim.
    ///
    /// Guarded on `status = 'pending'`; returns
    /// [`DomainError::Conflict`] if the claim was already resolved.
    async fn confirm(
        &self,
        id: ResultClaimId,
        confirmed_by_registration_id: TournamentRegistrationId,
        confirmed_by_user_id: UserId,
        was_auto: bool,
    ) -> Result<ResultClaim, DomainError>;

    /// Confirm a claim **and** apply its result to the match in a single
    /// transaction.
    ///
    /// Performs three writes atomically:
    /// 1. flip the claim to Confirmed (via the same path as
    ///    [`Self::confirm`]),
    /// 2. submit the claimed scores on the match row,
    /// 3. transition the match status to Completed.
    ///
    /// Replaces the previous `confirm(...) + submit_result(...) +
    /// complete(...)` chain in `ResultService::confirm_claim` /
    /// `auto_confirm_claim`. Partial failure of the chain left the
    /// claim marked Confirmed but the match still Pending, which
    /// dangled FK targets for the bracket progression saga. See audit
    /// item I5.
    ///
    /// The claim UPDATE is guarded on `status = 'pending'`: when two
    /// confirms race, exactly one wins and the other receives
    /// [`DomainError::Conflict`] (nothing is written for the loser —
    /// the whole transaction rolls back). This is what prevents the
    /// completion saga from running twice and double-counting
    /// round-robin/swiss standings.
    ///
    /// The match UPDATE is guarded too, on the match still accepting a
    /// result (`in_progress` / `awaiting_result`): a claim left pending on
    /// a match that was since forfeited, cancelled or ruled on gets
    /// `Conflict` instead of overwriting that decision.
    async fn confirm_and_apply_to_match(
        &self,
        id: ResultClaimId,
        confirmed_by_registration_id: TournamentRegistrationId,
        confirmed_by_user_id: Option<UserId>,
        was_auto: bool,
        match_id: TournamentMatchId,
        winner_registration_id: TournamentRegistrationId,
        loser_registration_id: TournamentRegistrationId,
        participant1_score: i32,
        participant2_score: i32,
    ) -> Result<ResultClaim, DomainError>;

    /// Supersede all pending claims for a match (when a new claim is submitted).
    async fn supersede_pending_claims(
        &self,
        match_id: TournamentMatchId,
        except_claim_id: ResultClaimId,
    ) -> Result<(), DomainError>;

    /// Create a new result claim and mark any prior pending claim for
    /// the same match as `Superseded`, all in one transaction.
    ///
    /// Replaces the sequential `update_status(Superseded) + create`
    /// pair in `ResultService::submit_claim`. Partial failure there
    /// left the old claim marked Superseded with no replacement, so
    /// the match had *no* actionable claim until the user resubmitted
    /// — and during that window both confirmation and auto-confirm
    /// treated the match as unclaimed. See audit I5.
    async fn create_and_supersede_pending(
        &self,
        create: CreateResultClaim,
    ) -> Result<ResultClaim, DomainError>;

    /// Find claims ready for auto-confirmation.
    async fn find_ready_for_auto_confirm(&self) -> Result<Vec<ResultClaim>, DomainError>;

    /// Bring a pending claim's auto-confirmation forward to `at`.
    ///
    /// Only moves it earlier, and only while the claim is still pending;
    /// returns whether anything changed. The lifecycle pass then confirms
    /// it through the normal path (completion saga included).
    async fn bring_forward_auto_confirm(
        &self,
        id: ResultClaimId,
        at: DateTime<Utc>,
    ) -> Result<bool, DomainError>;
}

/// Data for creating a result claim.
#[derive(Debug, Clone)]
pub struct CreateResultClaim {
    pub match_id: TournamentMatchId,
    pub submitted_by_registration_id: Option<TournamentRegistrationId>,
    pub submitted_by_user_id: Option<UserId>,
    /// Claim origin: `participant` (default), `server`, or `admin`.
    pub source: String,
    pub claimed_winner_registration_id: TournamentRegistrationId,
    pub participant1_score: i32,
    pub participant2_score: i32,
    pub game_results: Vec<GameResult>,
    pub auto_confirm_at: DateTime<Utc>,
    pub evidence_ids: Vec<EvidenceId>,
    pub demo_link_ids: Vec<DemoMatchLinkId>,
    pub notes: Option<String>,
}

/// Data for updating a result claim.
#[derive(Debug, Clone, Default)]
pub struct UpdateResultClaim {
    pub status: Option<ClaimStatus>,
    pub confirmed_at: Option<DateTime<Utc>>,
    pub confirmed_by_registration_id: Option<TournamentRegistrationId>,
    pub confirmed_by_user_id: Option<UserId>,
    pub was_auto_confirmed: Option<bool>,
}
