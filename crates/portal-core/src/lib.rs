//! Core types, IDs, and errors for the Gaming Portal.
//!
//! This crate provides the foundational types used across all other crates:
//! - Strongly-typed IDs using the newtype pattern
//! - Domain and validation errors
//! - Common type definitions (status enums, team roles, etc.)
//! - Permission constants for RBAC
//!
//! This crate has no async dependencies and can be used anywhere.

pub mod errors;
pub mod ids;
pub mod matchzy_overrides;
pub mod permissions;
pub mod types;
pub mod validation;

// Re-export commonly used types at crate root
pub use errors::{DomainError, FieldError, ValidationError};
pub use ids::{
    AdhocTeamId, ApiKeyId, AvailabilityExceptionId, AvailabilityWindowId, AwardId, AwardResultId,
    AwardTemplateId, BanId, DemoId, DemoMatchLinkId, DemoPlayerId, DiscoveredMatchId, DisputeId,
    DisputeMessageId, EvidenceId, ForfeitRecordId, GameId, GameSlug, LeagueId, LeagueInvitationId,
    LeagueMemberId, LeagueSeasonId, LeagueTeamId, LeagueTeamInvitationId, LeagueTeamMemberId,
    LeagueTeamSeasonId, LobbyId, MatchId, MatchLineupId, MatchLineupPlayerId, MatchStatusLogId,
    NotificationDeliveryId, NotificationId, PlayerGameProfileId, PlayerId, PlayerMatchHistoryId,
    PlayerMmStatsId, PlayerRatingHistoryId, ProgressionLogId, PugId, PugWheelSpinId, ResultClaimId,
    ResultReviewId, SagaId, ScheduleProposalId, SteamTrackingId, SuggestedTimeId,
    TournamentBracketId, TournamentId, TournamentInvitationId, TournamentMapPoolId,
    TournamentMatchGameId, TournamentMatchId, TournamentRegistrationId, TournamentStageId, UserId,
    VetoActionId, VetoDelegateId, VetoLobbyMessageId, VetoSessionId,
};
pub use types::{
    DemoCategory, DemoLinkType, DemoSource, DemoStatus, DemoUploadLinkNote, DemoUploadOutcome,
    EvidenceStorage, EvidenceType, MatchFormat, MatchFormatPlan, ParseScopeTypeError,
    PermissionScope, PugMapSelectionMode, PugStatus, ScopeType, SideSelectionMode, TournamentKind,
    VetoActionType, VetoFormatActionConfig, VetoFormatConfig,
};
