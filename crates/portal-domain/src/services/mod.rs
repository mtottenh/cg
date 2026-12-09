//! Domain services containing business logic.

pub mod audit;
pub mod award;
pub mod ban;
pub mod demo;
pub mod demo_sides;
pub mod discovered_match;
pub mod eligibility;
pub mod eligibility_service;
pub mod game_server;
pub mod league;
pub mod league_team;
pub mod notification;
pub mod permission;
pub mod player;
pub mod player_game_profile;
pub mod player_match_record;
pub mod pug;
pub mod settings_merge;
pub mod steam_tracking;
pub mod system_settings;
pub mod tournament;
pub mod user;

pub use audit::{AuditService, ChangeContext, ChangeDetector, FieldChange};
pub use award::{AwardService, CreateCustomAwardCommand, competition_ranks};
pub use ban::BanService;
pub use demo::{
    CatalogResult, DemoLineupMaterializer, DemoPlayerInput, DemoService, DemoWithPlayers,
    ProcessUnlinkedResult,
};
pub use demo_sides::DemoSideResolver;
pub use discovered_match::DiscoveredMatchService;
pub use eligibility_service::EligibilityService;
pub use league::LeagueService;
pub use league_team::{
    LeagueSeasonParticipantService, LeagueSeasonService, LeagueTeamInvitationService,
    LeagueTeamService, RosterLockOverride,
};
pub use notification::{NotificationEvent, NotificationPage, NotificationService};
pub use permission::PermissionService;
pub use player::{PlayerSearchResult, PlayerService};
pub use player_game_profile::PlayerGameProfileService;
pub use player_match_record::{MatchRecordReconciler, MatchRecordService};
pub use pug::{LockPlan, PugService, WheelDraw, WheelSegment};
pub use steam_tracking::SteamTrackingService;
pub use system_settings::SystemSettingsService;
pub use tournament::{BracketGenerator, GeneratedBracket, TournamentService};
pub use user::{
    AuthResult, LoginCommand, RegisterUserCommand, UserService, is_reserved_placeholder_email,
};
