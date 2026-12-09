#![allow(missing_docs)]
//! Database access layer for the Gaming Portal.
//!
//! This crate provides:
//! - Database row types (entities) that map directly to SQL tables
//! - Repository implementations for data access
//! - Adapters that implement domain repository traits
//! - Transaction support for atomic operations
//! - Migrations
//!
//! ## Architecture
//!
//! This crate follows a strict separation between database types and domain types:
//!
//! - **DB Entities** (`entities` module): Flat structs that derive `sqlx::FromRow`,
//!   with nullable fields matching the database schema exactly.
//!
//! - **Adapters** (`adapters` module): Implement domain repository traits,
//!   converting DB entities to domain types via `From` implementations.
//!
//! - **Repositories** (`repositories` module): Lower-level data access that
//!   returns raw DB rows. Used by adapters internally.
//!
//! - **Transaction** (`transaction` module): Transaction support for executing
//!   multiple operations atomically.

pub mod adapters;
pub mod entities;
pub mod error;
pub mod pool;
pub mod repositories;
pub mod secret_box;
pub mod transaction;

pub use adapters::{
    MatchCompletionTxInput, MatchCompletionTxOutput, PgAdhocTeamRepository,
    PgAdminServerCommandRepository, PgAgentCertRepository, PgApiKeyRepository,
    PgAvailabilityOverrideRepository, PgAvailabilityWindowRepository, PgAwardRepository,
    PgBanRepository, PgDemoMatchLinkRepository, PgDemoPlayerRepository,
    PgDemoPlayerStatsRepository, PgDemoRepository, PgDemoSideEvidenceRepository,
    PgDemoUploadAttemptRepository, PgDiscoveredMatchRepository, PgDisputeMessageRepository,
    PgDisputeRepository, PgEntityChangeRepository, PgEvidenceRepository, PgForfeitRecordRepository,
    PgGameServerRepository, PgGameServerUpdateRepository, PgLeagueInvitationRepository,
    PgLeagueMemberRepository, PgLeagueRepository, PgLeagueSeasonParticipantRepository,
    PgLeagueSeasonRepository, PgLeagueTeamInvitationRepository, PgLeagueTeamMemberRepository,
    PgLeagueTeamRepository, PgLeagueTeamSeasonRepository, PgMatchLineupRepository,
    PgMatchStatusLogRepository, PgMatchSubstitutionRepository, PgNotificationRepository,
    PgPermissionRepository, PgPlayerGameProfileRepository, PgPlayerMatchHistoryRepository,
    PgPlayerMatchRecordRepository, PgPlayerMmStatsRepository, PgPlayerRatingHistoryRepository,
    PgPlayerRepository, PgProgressionLogRepository, PgPugRepository, PgRefreshTokenRepository,
    PgResultClaimRepository, PgResultReviewRepository, PgSagaExecutionRepository,
    PgScheduleProposalRepository, PgServerBookingRepository, PgServerEventRepository,
    PgServerReservationRepository, PgSteamTrackingRepository, PgSuggestedTimeRepository,
    PgSystemSettingsRepository, PgTournamentBracketRepository, PgTournamentInvitationRepository,
    PgTournamentMapPoolRepository, PgTournamentMatchGameRepository, PgTournamentMatchRepository,
    PgTournamentRegistrationRepository, PgTournamentRepository, PgTournamentStageRepository,
    PgTournamentStandingsRepository, PgUserRepository, PgVetoActionRepository,
    PgVetoDelegateRepository, PgVetoLobbyMessageRepository, PgVetoSessionRepository,
    complete_match_in_transaction,
};
pub use entities::NewUserRole;
pub use error::RepositoryError;
pub use pool::{DbPool, PoolConfig, create_pool};
pub use repositories::{
    ActionItem, ActionItemRepository, GameRepository, PermissionRepository, PlatformStats,
    RoleRepository, StatsRepository,
};
pub use secret_box::SecretBox;
pub use transaction::{DbTransaction, Transactional, begin_transaction, with_transaction};

/// Re-export sqlx types for convenience.
pub use sqlx::{PgPool, Postgres};
