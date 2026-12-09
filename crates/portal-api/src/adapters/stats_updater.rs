//! Stats updater adapter for the match completion saga.
//!
//! Wraps the PlayerGameProfileService + PluginManager + demo repos to implement
//! the MatchStatsUpdater trait. The win/loss counters come from reconciling the
//! match's records (see `portal_domain::entities::player_match_record`). When
//! demo data is available, it also builds a `DemoData` (game-agnostic), has the
//! plugin produce a `MatchData`, and applies `calculate_player_stats` to each
//! credited player's cumulative `game_specific_stats` once.

use async_trait::async_trait;
use portal_core::{DomainError, GameId, PlayerId, TournamentMatchId, TournamentRegistrationId};
use portal_db::GameRepository;
use portal_domain::entities::demo::{Demo, DemoPlayer, ParsedDemoMetadata};
use portal_domain::entities::player_match_record::MatchRecordsReconciliation;
use portal_domain::repositories::demo::DemoMatchLinkRepository;
use portal_domain::repositories::tournament::{TournamentMatchRepository, TournamentRepository};
use portal_domain::services::MatchRecordReconciler;
use portal_domain::services::tournament::MatchStatsUpdater;
use portal_plugins::PluginManager;
use portal_plugins::types::{DemoData, DemoPlayerData, MatchData};
use serde_json::Value;
use std::sync::Arc;
use tracing::{debug, warn};

use crate::state::{AppMatchRecordService, AppPlayerGameProfileService};

/// Adapter that wraps the record service + tournament repos + demo repos +
/// PluginManager to implement MatchStatsUpdater.
pub struct StatsUpdaterAdapter<TMR, TR, DMLR> {
    match_repo: Arc<TMR>,
    tournament_repo: Arc<TR>,
    demo_link_repo: Arc<DMLR>,
    game_repo: GameRepository,
    profile_service: AppPlayerGameProfileService,
    record_service: AppMatchRecordService,
    plugin_manager: Arc<PluginManager>,
}

impl<TMR, TR, DMLR> StatsUpdaterAdapter<TMR, TR, DMLR> {
    /// Create a new adapter.
    pub fn new(
        match_repo: Arc<TMR>,
        tournament_repo: Arc<TR>,
        demo_link_repo: Arc<DMLR>,
        game_repo: GameRepository,
        profile_service: AppPlayerGameProfileService,
        record_service: AppMatchRecordService,
        plugin_manager: Arc<PluginManager>,
    ) -> Self {
        Self {
            match_repo,
            tournament_repo,
            demo_link_repo,
            game_repo,
            profile_service,
            record_service,
            plugin_manager,
        }
    }
}

/// Build a game-agnostic `DemoData` from domain entities.
///
/// This maps the domain's `Demo`/`DemoPlayer`/`ParsedDemoMetadata` into the plugin
/// system's `DemoData`. Player stats are serialized as raw JSON so the plugin can
/// interpret the fields according to its own schema.
fn build_demo_data(
    match_id: TournamentMatchId,
    game_id: GameId,
    demo: &Demo,
    metadata: &ParsedDemoMetadata,
    demo_players: &[DemoPlayer],
) -> DemoData {
    let players: Vec<DemoPlayerData> = demo_players
        .iter()
        .map(|dp| {
            // Serialize the domain DemoPlayerStats into raw JSON for the plugin
            let stats = serde_json::to_value(&dp.stats).unwrap_or_default();
            DemoPlayerData {
                player_id: dp.player_id.map(|id| id.as_uuid()),
                player_name: dp.player_name.clone(),
                team_name: dp.team_name.clone(),
                stats,
            }
        })
        .collect();

    DemoData {
        match_id: match_id.as_uuid(),
        game_id: game_id.to_string(),
        map_name: metadata.map_name.clone(),
        duration_seconds: metadata.duration_seconds.unwrap_or(0) as u64,
        team1_name: metadata.team1_name.clone(),
        team2_name: metadata.team2_name.clone(),
        team1_score: metadata.team1_score,
        team2_score: metadata.team2_score,
        players,
        raw_stats: demo.stats_json.clone().unwrap_or_default(),
    }
}

impl<TMR, TR, DMLR> StatsUpdaterAdapter<TMR, TR, DMLR>
where
    TMR: TournamentMatchRepository + 'static,
    TR: TournamentRepository + 'static,
    DMLR: DemoMatchLinkRepository + 'static,
{
    /// Reconcile the match's records, then apply the match's cumulative
    /// game stats to every credited player still owed them. Who is credited
    /// with which outcome is derived from the match row and its lineups (the
    /// registration's own player when it has no lineup), and the profile
    /// counters are recomputed from the ledger — never bumped blindly, so a
    /// later lineup or result change corrects them. A completion whose
    /// stats step failed is caught up by the next reconciliation.
    pub async fn reconcile_and_apply(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<MatchRecordsReconciliation, DomainError> {
        let reconciled = self.record_service.reconcile_match(match_id, false).await?;
        self.apply_pending_game_stats(match_id).await?;
        Ok(reconciled)
    }

    /// Apply the match's game stats to its credited players whose ledger row
    /// has not had them yet. Returns how many were applied.
    async fn apply_pending_game_stats(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<usize, DomainError> {
        let pending = self.record_service.pending_game_stats(match_id).await?;
        if pending.is_empty() {
            return Ok(0);
        }
        let match_ = self
            .match_repo
            .find_by_id(match_id)
            .await?
            .ok_or(DomainError::TournamentMatchNotFound(match_id))?;
        let tournament = self
            .tournament_repo
            .find_by_id(match_.tournament_id)
            .await?
            .ok_or(DomainError::TournamentNotFound(match_.tournament_id))?;
        // Stats separation: PUG results never touch player_game_profiles
        // (the reconciliation credits nobody in a PUG either). PUG stats are
        // served from demo_players rows via demos.category = 'pug'.
        if tournament.kind == portal_core::types::TournamentKind::Pug {
            return Ok(0);
        }
        let game_id = tournament.game_id;
        let plugin = self
            .game_repo
            .find_by_id(game_id.as_uuid())
            .await
            .ok()
            .flatten()
            .and_then(|game| self.plugin_manager.get(&game.plugin_id));
        let match_data = if let Some(ref plugin) = plugin {
            self.try_build_match_data(match_id, game_id, plugin.as_ref())
                .await
        } else {
            None
        };
        if match_data.is_none() {
            debug!(match_id = %match_id, "No demo data available — game stats left as they are");
        }
        let mut applied = 0;
        for player_id in pending {
            let new_stats = self
                .calculate_new_stats(player_id, game_id, &plugin, &match_data)
                .await;
            if self
                .record_service
                .apply_game_stats_once(player_id, game_id, match_id, &new_stats)
                .await?
            {
                applied += 1;
                debug!(player_id = %player_id, game_id = %game_id, "Applied match game stats");
            }
        }
        Ok(applied)
    }
}

#[async_trait]
impl<TMR, TR, DMLR> MatchStatsUpdater for StatsUpdaterAdapter<TMR, TR, DMLR>
where
    TMR: TournamentMatchRepository + 'static,
    TR: TournamentRepository + 'static,
    DMLR: DemoMatchLinkRepository + 'static,
{
    async fn update_player_stats(
        &self,
        match_id: TournamentMatchId,
        winner_registration_id: TournamentRegistrationId,
        loser_registration_id: TournamentRegistrationId,
        _is_forfeit: bool,
    ) -> Result<(), DomainError> {
        let reconciled = self.reconcile_and_apply(match_id).await?;
        if reconciled.records.is_empty() {
            warn!(
                match_id = %match_id,
                winner = %winner_registration_id,
                loser = %loser_registration_id,
                left_alone = reconciled.left_alone,
                "No credited players — no lineup and no individual registration player"
            );
        }
        Ok(())
    }

    async fn reconcile_match_records(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<(), DomainError> {
        self.reconcile_and_apply(match_id).await.map(|_| ())
    }
}

#[async_trait]
impl<TMR, TR, DMLR> MatchRecordReconciler for StatsUpdaterAdapter<TMR, TR, DMLR>
where
    TMR: TournamentMatchRepository + 'static,
    TR: TournamentRepository + 'static,
    DMLR: DemoMatchLinkRepository + 'static,
{
    async fn reconcile_match_records(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<MatchRecordsReconciliation, DomainError> {
        self.reconcile_and_apply(match_id).await
    }
}

impl<TMR, TR, DMLR> StatsUpdaterAdapter<TMR, TR, DMLR>
where
    DMLR: DemoMatchLinkRepository,
{
    /// Try to fetch demo data and have the plugin build a `MatchData` from it.
    ///
    /// Returns `None` if no suitable demo data exists or if the plugin can't parse it.
    async fn try_build_match_data(
        &self,
        match_id: TournamentMatchId,
        game_id: GameId,
        plugin: &dyn portal_plugins::traits::GamePlugin,
    ) -> Option<MatchData> {
        let links = match self.demo_link_repo.find_by_match_with_demos(match_id).await {
            Ok(links) => links,
            Err(e) => {
                warn!(
                    match_id = %match_id,
                    error = %e,
                    "Failed to fetch demo data for stats — falling back to counters only"
                );
                return None;
            }
        };

        // Use the first demo that has parsed metadata and players
        for link_data in links {
            let Some(metadata) = link_data.demo.metadata.as_ref() else {
                continue;
            };
            if link_data.players.is_empty() {
                continue;
            }

            let demo_data = build_demo_data(
                match_id,
                game_id,
                &link_data.demo,
                metadata,
                &link_data.players,
            );

            match plugin.build_match_data_from_demo(&demo_data) {
                Ok(match_data) => return Some(match_data),
                Err(e) => {
                    warn!(
                        match_id = %match_id,
                        error = %e,
                        "Plugin failed to build MatchData from demo — trying next demo"
                    );
                }
            }
        }

        None
    }

    /// Calculate updated game_specific_stats for a player.
    ///
    /// If demo-derived `MatchData` + plugin are available, delegates to the plugin's
    /// `calculate_player_stats`. Otherwise returns existing stats unchanged (only the
    /// SQL counters get bumped).
    async fn calculate_new_stats(
        &self,
        player_id: PlayerId,
        game_id: GameId,
        plugin: &Option<Arc<dyn portal_plugins::traits::GamePlugin>>,
        match_data: &Option<MatchData>,
    ) -> Value {
        let existing = self
            .profile_service
            .get_profile(player_id, game_id)
            .await
            .ok()
            .flatten()
            .map(|p| p.game_specific_stats)
            .unwrap_or_default();

        // Try plugin-based calculation if we have both plugin and demo-derived MatchData
        if let (Some(plugin), Some(data)) = (plugin, match_data) {
            match plugin.calculate_player_stats(data, player_id.as_uuid(), &existing) {
                Ok(new_stats) => return new_stats,
                Err(e) => {
                    // Player might not be in the demo (e.g. sub who didn't play).
                    // Fall through to return existing stats unchanged.
                    debug!(
                        player_id = %player_id,
                        error = %e,
                        "Plugin stats calculation failed — preserving existing stats"
                    );
                }
            }
        }

        existing
    }
}
