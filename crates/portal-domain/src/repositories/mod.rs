//! Repository traits for data access.
//!
//! These traits define the interface between domain services and data storage.
//! Implementations are in the `portal-db` crate.

pub mod api_key;
pub mod audit;
pub mod availability;
pub mod award;
pub mod ban;
pub mod demo;
pub mod demo_sides;
pub mod demo_stats;
pub mod demo_upload;
pub mod discovered_match;
pub mod dispute;
pub mod evidence;
pub mod forfeit;
pub mod game_server;
pub mod game_server_update;
pub mod league;
pub mod league_team;
pub mod match_lifecycle;
pub mod match_lineup;
pub mod match_rescue;
pub mod notification;
pub mod permission;
pub mod player_game_profile;
pub mod player_match_history;
pub mod player_match_record;
pub mod player_mm_stats;
pub mod player_rating_history;
pub mod pug;
pub mod refresh_token;
pub mod result_review;
pub mod schedule_proposal;
pub mod steam_tracking;
pub mod system_settings;
pub mod tournament;
pub mod user;
pub mod veto_delegate;
pub mod veto_lobby_message;

pub use api_key::{ApiKeyRepository, CreateApiKey};
pub use audit::{CreateEntityChange, EntityChangeRepository};
pub use availability::{
    AvailabilityOverrideRepository, AvailabilityWindowRepository, SuggestedTimeRepository,
};
pub use award::{
    AwardRepository, CreateAward, CreateAwardResult, PlayerTrophy, UpdateAwardPresentation,
};
pub use ban::{BanRepository, PaginatedBans, PaginationMeta};
pub use demo::{
    CreateDemo, CreateDemoMatchLink, CreateDemoPlayer, DemoMatchLinkRepository,
    DemoMatchLinkWithData, DemoPlayerRepository, DemoRepository,
};
pub use demo_sides::DemoSideEvidenceRepository;
pub use demo_stats::{
    CURRENT_EXTRACTOR_VERSION, DemoPlayerStatsRepository, DemoStatFact, LeaderboardEntry,
    LeaderboardQuery, LeaderboardScope, PlayerStatsEntry, PlayerStatsQuery, PlayerStatsSort,
};
pub use demo_upload::{
    CreateDemoUploadAttempt, DemoUploadAttemptFilter, DemoUploadAttemptRepository,
};
pub use discovered_match::{CreateDiscoveredMatch, DiscoveredMatchRepository};
pub use dispute::{
    CreateDispute, CreateDisputeMessage, DisputeMessageRepository, DisputeRepository, UpdateDispute,
};
pub use evidence::{
    CreateEvidence, CreateEvidenceAccessLog, CreateProgressionLog, CreateSagaExecution,
    EvidenceRepository, ProgressionLog, ProgressionLogRepository, ProgressionType,
    SagaExecutionRepository, UpdateEvidence,
};
pub use forfeit::{CreateForfeitRecord, ForfeitRecordRepository};
pub use game_server::{
    AdminServerCommandRepository, AgentCertRepository, CreateAdminServerCommand,
    CreateAgentCertificate, CreateGameServer, CreateMatchSubstitution, CreateServerBooking,
    CreateServerEvent, CreateServerReservation, GameServerRepository, HeartbeatStatus,
    MatchSubstitutionRepository, RecordHeartbeat, ScheduleSubstitutionReapply,
    ServerBookingRepository, ServerEventRepository, ServerReservationRepository,
    SubstitutionReapply, UpdateGameServer, substitution_status_sources,
};
pub use game_server_update::{CreateUpdateJob, GameServerUpdateRepository};
pub use league::{
    AddLeagueMember, CreateLeague, CreateLeagueInvitation, LeagueInvitationRepository,
    LeagueMemberRepository, LeagueRepository, UpdateLeague,
};
pub use league_team::{
    AddLeagueTeamMember, CreateLeagueSeason, CreateLeagueTeam, CreateLeagueTeamInvitation,
    LeagueSeasonRepository, LeagueTeamInvitationRepository, LeagueTeamMemberRepository,
    LeagueTeamRepository, LeagueTeamSeasonRepository, TeamImage, UpdateLeagueSeason,
    UpdateLeagueTeam,
};
pub use match_lifecycle::{CreateMatchStatusLog, MatchStatusLogRepository};
pub use match_lineup::{MatchLineupRepository, MaterializeDemoLineup, ReplaceDemoGameLineup};
pub use notification::NotificationRepository;
pub use permission::PermissionRepository;
pub use player_game_profile::PlayerGameProfileRepository;
pub use player_match_history::{CreatePlayerMatchHistory, PlayerMatchHistoryRepository};
pub use player_match_record::PlayerMatchRecordRepository;
pub use player_mm_stats::{AccumulateMatchStats, PlayerMmStatsRepository};
pub use player_rating_history::{
    CreatePlayerRatingHistory, PlayerRatingHistoryRepository, RatingStats,
};
pub use pug::{AdhocTeamRepository, CreatePug, CreateWheelSpin, PugRepository};
pub use refresh_token::RefreshTokenRepository;
pub use result_review::{CreateResultReview, ResultReviewRepository};
pub use schedule_proposal::ScheduleProposalRepository;
pub use steam_tracking::{CreateSteamTracking, SteamTrackingRepository};
pub use tournament::{
    CreateResultClaim, CreateTournament, CreateTournamentBracket, CreateTournamentInvitation,
    CreateTournamentMatch, CreateTournamentMatchGame, CreateTournamentRegistration,
    CreateTournamentStage, CreateTournamentStanding, CreateVetoAction, CreateVetoSession,
    ParticipantSlot, ResultClaimRepository, TournamentBracketRepository, TournamentFilters,
    TournamentInvitationRepository, TournamentMapPoolRepository, TournamentMatchGameRepository,
    TournamentMatchRepository, TournamentRegistrationRepository, TournamentRepository,
    TournamentStageRepository, TournamentStandingsRepository, UpdateResultClaim, UpdateTournament,
    UpdateTournamentBracket, UpdateTournamentMatch, UpdateTournamentMatchGame,
    UpdateTournamentRegistration, UpdateTournamentStage, UpdateVetoSession,
    UpsertTournamentMapPool, VetoActionRepository, VetoSessionRepository,
};
pub use user::{
    CreatePlayer, CreateUser, PlayerRepository, PlayerSearchFilters, ProfileImage, UpdatePlayer,
    UserRepository,
};
pub use veto_delegate::{CreateVetoDelegate, VetoDelegateRepository};
pub use veto_lobby_message::{CreateVetoLobbyMessage, VetoLobbyMessageRepository};
