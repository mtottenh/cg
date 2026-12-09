//! Adapters that implement domain repository traits.
//!
//! These adapters bridge the gap between the database layer and the domain layer
//! by implementing domain traits and converting between db row types and domain entities.

mod api_key;
mod audit;
mod availability;
mod award;
mod ban;
mod demo;
mod demo_sides;
mod demo_stats;
mod demo_upload;
mod discovered_match;
mod dispute;
mod evidence;
mod forfeit;
mod game_server;
mod game_server_update;
mod league;
mod league_team;
mod match_lineup;
mod notification;
mod permission;
mod player_game_profile;
mod player_match_history;
mod player_match_record;
mod player_mm_stats;
mod player_rating_history;
mod pug;
mod refresh_token;
mod result_review;
mod saga;
mod steam_tracking;
mod system_settings;
mod tournament;
mod user;
mod veto_delegate;
mod veto_lobby_message;

pub use api_key::PgApiKeyRepository;
pub use audit::PgEntityChangeRepository;
pub use availability::{
    PgAvailabilityOverrideRepository, PgAvailabilityWindowRepository, PgSuggestedTimeRepository,
};
pub use award::PgAwardRepository;
pub use ban::PgBanRepository;
pub use demo::{PgDemoMatchLinkRepository, PgDemoPlayerRepository, PgDemoRepository};
pub use demo_sides::PgDemoSideEvidenceRepository;
pub use demo_stats::PgDemoPlayerStatsRepository;
pub use demo_upload::PgDemoUploadAttemptRepository;
pub use discovered_match::PgDiscoveredMatchRepository;
pub use dispute::{PgDisputeMessageRepository, PgDisputeRepository};
pub use evidence::PgEvidenceRepository;
pub use forfeit::PgForfeitRecordRepository;
pub use game_server::{
    PgAdminServerCommandRepository, PgAgentCertRepository, PgGameServerRepository,
    PgMatchSubstitutionRepository, PgServerBookingRepository, PgServerEventRepository,
    PgServerReservationRepository,
};
pub use game_server_update::PgGameServerUpdateRepository;
pub use league::{PgLeagueInvitationRepository, PgLeagueMemberRepository, PgLeagueRepository};
pub use league_team::{
    PgLeagueSeasonParticipantRepository, PgLeagueSeasonRepository,
    PgLeagueTeamInvitationRepository, PgLeagueTeamMemberRepository, PgLeagueTeamRepository,
    PgLeagueTeamSeasonRepository,
};
pub use match_lineup::PgMatchLineupRepository;
pub use notification::PgNotificationRepository;
pub use permission::PgPermissionRepository;
pub use player_game_profile::PgPlayerGameProfileRepository;
pub use player_match_history::PgPlayerMatchHistoryRepository;
pub use player_match_record::PgPlayerMatchRecordRepository;
pub use player_mm_stats::PgPlayerMmStatsRepository;
pub use player_rating_history::PgPlayerRatingHistoryRepository;
pub use pug::{PgAdhocTeamRepository, PgPugRepository};
pub use refresh_token::PgRefreshTokenRepository;
pub use result_review::PgResultReviewRepository;
pub use saga::{PgProgressionLogRepository, PgSagaExecutionRepository};
pub use steam_tracking::PgSteamTrackingRepository;
pub use system_settings::PgSystemSettingsRepository;
pub use tournament::{
    MatchCompletionTxInput, MatchCompletionTxOutput, PgMatchRescueRepository,
    PgMatchStatusLogRepository, PgResultClaimRepository, PgScheduleProposalRepository,
    PgTournamentBracketRepository, PgTournamentInvitationRepository, PgTournamentMapPoolRepository,
    PgTournamentMatchGameRepository, PgTournamentMatchRepository,
    PgTournamentRegistrationRepository, PgTournamentRepository, PgTournamentStageRepository,
    PgTournamentStandingsRepository, PgVetoActionRepository, PgVetoSessionRepository,
    complete_match_in_transaction,
};
pub use user::{PgPlayerRepository, PgUserRepository};
pub use veto_delegate::PgVetoDelegateRepository;
pub use veto_lobby_message::PgVetoLobbyMessageRepository;
