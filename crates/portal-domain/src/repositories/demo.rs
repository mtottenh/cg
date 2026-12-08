//! Demo repository traits.
//!
//! Repository for demo catalog operations.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use portal_core::{
    DemoCategory, DemoId, DemoLinkType, DemoMatchLinkId, DemoPlayerId, DemoStatus, DomainError,
    GameId, LeagueId, PlayerId, TournamentId, TournamentMatchId, UserId,
};

use crate::entities::demo::{
    Demo, DemoFilter, DemoListResult, DemoMatchLink, DemoPlayer, DemoPlayerStats,
    ParsedDemoMetadata,
};

// =============================================================================
// DEMO REPOSITORY
// =============================================================================

/// Repository trait for demo catalog operations.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait DemoRepository: Send + Sync {
    /// Find demo by ID.
    async fn find_by_id(&self, id: DemoId) -> Result<Option<Demo>, DomainError>;

    /// Find demo by S3 key (unique identifier in bucket).
    async fn find_by_s3_key(&self, bucket: &str, key: &str) -> Result<Option<Demo>, DomainError>;

    /// List demos with filtering and pagination.
    async fn list(&self, filter: DemoFilter) -> Result<DemoListResult, DomainError>;

    /// Create a new demo entry.
    async fn create(&self, demo: CreateDemo) -> Result<Demo, DomainError>;

    /// Update demo metadata after stats processing.
    async fn update_stats(
        &self,
        id: DemoId,
        metadata: ParsedDemoMetadata,
        stats_json: serde_json::Value,
    ) -> Result<Demo, DomainError>;

    /// Update demo status (processing state).
    async fn update_status(&self, id: DemoId, status: DemoStatus) -> Result<Demo, DomainError>;

    /// Mark demo stats fetch as failed with error message.
    async fn mark_stats_failed(&self, id: DemoId, error: &str) -> Result<Demo, DomainError>;

    /// Categorize a demo.
    async fn categorize(
        &self,
        id: DemoId,
        category: DemoCategory,
        by_user_id: UserId,
    ) -> Result<Demo, DomainError>;

    /// Set demo visibility (hide/unhide).
    async fn set_visibility(
        &self,
        id: DemoId,
        is_hidden: bool,
        by_user_id: UserId,
    ) -> Result<Demo, DomainError>;

    /// Associate demo with league/tournament.
    async fn associate(
        &self,
        id: DemoId,
        league_id: Option<LeagueId>,
        tournament_id: Option<TournamentId>,
    ) -> Result<Demo, DomainError>;

    /// Set admin notes on a demo.
    async fn set_admin_notes(&self, id: DemoId, notes: Option<String>)
    -> Result<Demo, DomainError>;

    /// Find demos pending stats processing.
    async fn find_pending_processing(&self, limit: i64) -> Result<Vec<Demo>, DomainError>;

    /// Find ready demos (stats present) with no match links, oldest first.
    ///
    /// Feeds the auto-link backfill pass.
    async fn find_ready_unlinked(&self, limit: i64) -> Result<Vec<Demo>, DomainError>;

    /// Count demos by status (for admin dashboard).
    ///
    /// `game_id` scopes the rollup to one game; `None` counts every game.
    /// P-144: this took no argument at all, so per-game admin surfaces rendered
    /// a cross-game total and a CS2 admin saw numbers inflated by every other
    /// game's demos.
    async fn count_by_status(
        &self,
        game_id: Option<GameId>,
    ) -> Result<Vec<(DemoStatus, i64)>, DomainError>;

    /// Delete a demo (hard delete, use with caution).
    async fn delete(&self, id: DemoId) -> Result<(), DomainError>;

    /// Find demos matching a match context (for evidence discovery).
    ///
    /// Searches for ready, visible demos where at least one player's steam_id
    /// matches, optionally filtered by time window and excluding already-linked demos.
    async fn find_matching_for_context(
        &self,
        game_id: GameId,
        steam_ids: &[String],
        time_from: Option<DateTime<Utc>>,
        time_to: Option<DateTime<Utc>>,
        exclude_match_id: Option<TournamentMatchId>,
        limit: i64,
    ) -> Result<Vec<Demo>, DomainError>;
}

/// Data for creating a demo catalog entry.
#[derive(Debug, Clone)]
pub struct CreateDemo {
    pub game_id: GameId,
    pub file_name: String,
    pub s3_bucket: String,
    pub s3_key: String,
    pub file_size_bytes: Option<i64>,
    pub discovered_at: DateTime<Utc>,
}

// =============================================================================
// DEMO MATCH LINK REPOSITORY
// =============================================================================

/// Repository trait for demo-match link operations.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait DemoMatchLinkRepository: Send + Sync {
    /// Find link by ID.
    async fn find_by_id(&self, id: DemoMatchLinkId) -> Result<Option<DemoMatchLink>, DomainError>;

    /// Find links by multiple IDs.
    async fn find_by_ids(&self, ids: &[DemoMatchLinkId])
    -> Result<Vec<DemoMatchLink>, DomainError>;

    /// Find all links for a demo.
    async fn find_by_demo(&self, demo_id: DemoId) -> Result<Vec<DemoMatchLink>, DomainError>;

    /// Find all links for a match.
    async fn find_by_match(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Vec<DemoMatchLink>, DomainError>;

    /// Create an auto-link whose map number is taken from the series:
    /// the one game of the match on `map_name` (case-insensitive), when the
    /// map is played once in the series and no other demo holds that game.
    /// Otherwise the link is unnumbered. `link.game_number` is ignored. The
    /// numbering and the insert run under the match's lineup lock, so two
    /// demos of one map auto-linking at once cannot both take the number.
    async fn create_numbered_by_map(
        &self,
        link: CreateDemoMatchLink,
        map_name: Option<String>,
    ) -> Result<DemoMatchLink, DomainError>;

    /// Set or change a link's map number. A number another demo of the match
    /// already holds is a conflict.
    async fn set_game_number(
        &self,
        id: DemoMatchLinkId,
        game_number: Option<i32>,
    ) -> Result<DemoMatchLink, DomainError>;

    /// Links whose demo has players resolved to accounts but whose match has
    /// no demo-derived lineup rows for the link's game number yet, oldest
    /// first. Feeds the lineup backfill.
    async fn find_missing_demo_lineup(&self, limit: i64)
    -> Result<Vec<DemoMatchLink>, DomainError>;

    /// Find all links for a match with full demo and player data.
    ///
    /// Returns tuples of (link, demo, players) for each linked demo.
    async fn find_by_match_with_demos(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Vec<DemoMatchLinkWithData>, DomainError>;

    /// Find link between specific demo and match.
    async fn find_by_demo_and_match(
        &self,
        demo_id: DemoId,
        match_id: TournamentMatchId,
    ) -> Result<Option<DemoMatchLink>, DomainError>;

    /// Create a new demo-match link.
    async fn create(&self, link: CreateDemoMatchLink) -> Result<DemoMatchLink, DomainError>;

    /// Record the outcome of validating this link's demo against the match's
    /// claimed result.
    ///
    /// `validated` is the *verdict*, not "a validation ran". P-111: this took
    /// only the result JSON and unconditionally set `validated = true`, so a
    /// validation that found the demo contradicting the claim would have lit
    /// the green "Validated" chip on `DemoBrowser` and `EvidenceDisplay` —
    /// worse than the dead chip it replaced. The failing verdict is still
    /// persisted (in `validation_result`, with `validated_at`) so the operator
    /// can see the errors; it just does not claim the demo corroborates.
    async fn mark_validated(
        &self,
        id: DemoMatchLinkId,
        validated: bool,
        validation_result: serde_json::Value,
    ) -> Result<DemoMatchLink, DomainError>;

    /// Delete a link (unlink demo from match).
    async fn delete(&self, id: DemoMatchLinkId) -> Result<(), DomainError>;

    /// Delete all links for a demo.
    async fn delete_by_demo(&self, demo_id: DemoId) -> Result<(), DomainError>;
}

/// Data for creating a demo-match link.
#[derive(Debug, Clone)]
pub struct CreateDemoMatchLink {
    pub demo_id: DemoId,
    pub match_id: TournamentMatchId,
    pub game_number: Option<i32>,
    pub link_type: DemoLinkType,
    pub confidence_score: Option<f32>,
    pub linked_by_user_id: Option<UserId>,
}

// =============================================================================
// DEMO PLAYER REPOSITORY
// =============================================================================

/// Repository trait for demo player operations.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait DemoPlayerRepository: Send + Sync {
    /// Find player entry by ID.
    async fn find_by_id(&self, id: DemoPlayerId) -> Result<Option<DemoPlayer>, DomainError>;

    /// Find all players in a demo.
    async fn find_by_demo(&self, demo_id: DemoId) -> Result<Vec<DemoPlayer>, DomainError>;

    /// Find demos by Steam ID (player's game identity).
    async fn find_demos_by_steam_id(&self, steam_id: &str) -> Result<Vec<DemoId>, DomainError>;

    /// Find player entries by Steam ID.
    async fn find_by_steam_id(&self, steam_id: &str) -> Result<Vec<DemoPlayer>, DomainError>;

    /// Create player entries for a demo (batch insert).
    async fn create_batch(
        &self,
        demo_id: DemoId,
        players: Vec<CreateDemoPlayer>,
    ) -> Result<Vec<DemoPlayer>, DomainError>;

    /// Link a demo player to a portal player account.
    async fn link_to_player(
        &self,
        id: DemoPlayerId,
        player_id: PlayerId,
    ) -> Result<DemoPlayer, DomainError>;

    /// Resolve unlinked demo player rows to portal player accounts by
    /// matching `steam_id` against `players.steam_id_64`.
    ///
    /// Returns the number of rows that were linked.
    async fn resolve_player_links(&self, demo_id: DemoId) -> Result<u64, DomainError>;

    // NOTE (§0b correction 2026-07-24): a `restrict_attribution_to_lineup`
    // method briefly lived here, NULLing player_id for demo players outside the
    // match's lineup. REMOVED: attribution follows registration — a registered
    // player in a map's demo is attributed for that map, full stop; only
    // accountless players stay NULL (the base Steam-ID join already does this).
    // The original P-25 worry — a registered player credited for a match whose
    // demo they are not in — is already bounded by the demo→match link plus the
    // per-demo scoping of every stat row: a player absent from the demo has no
    // rows to attribute. The lineup is review/eligibility input, never an
    // attribution gate.

    /// Delete all player entries for a demo.
    async fn delete_by_demo(&self, demo_id: DemoId) -> Result<(), DomainError>;
}

/// Data for creating a demo player entry.
#[derive(Debug, Clone)]
pub struct CreateDemoPlayer {
    pub steam_id: String,
    pub player_name: String,
    pub team_name: Option<String>,
    pub stats: DemoPlayerStats,
}

// =============================================================================
// DEMO MATCH LINK WITH DATA
// =============================================================================

/// A demo-match link with full demo and player data.
#[derive(Debug, Clone)]
pub struct DemoMatchLinkWithData {
    /// The link between demo and match.
    pub link: DemoMatchLink,
    /// The demo details.
    pub demo: Demo,
    /// The players in this demo.
    pub players: Vec<DemoPlayer>,
}
