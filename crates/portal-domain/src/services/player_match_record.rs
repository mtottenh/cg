//! Keeping profile win/loss records in line with match results and lineups.
//!
//! See [`crate::entities::player_match_record`] for the model: the ledger
//! says who is credited with which outcome of which match, and the profile
//! counters are derived from it.

use std::sync::Arc;

use async_trait::async_trait;
use portal_core::{DomainError, GameId, PlayerId, TournamentMatchId};
use tracing::{info, instrument, warn};

use crate::entities::player_match_record::{
    LineupRebuildPreview, MatchRecordsReconciliation, PlayerRecordChange,
};
use crate::repositories::match_lineup::ReplaceDemoGameLineup;
use crate::repositories::player_match_record::GameStatsCalculator;
use crate::repositories::player_match_record::PlayerMatchRecordRepository;

/// Reconciles a match's records after anything that can change who played
/// it or who won it. Object-safe so services that change lineups or results
/// can hold one without taking on its generics.
#[async_trait]
pub trait MatchRecordReconciler: Send + Sync {
    /// Bring the match's ledger rows and its players' records in line with
    /// its current lineups and result. Idempotent.
    async fn reconcile_match_records(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<MatchRecordsReconciliation, DomainError>;
}

/// Service over the record ledger.
pub struct MatchRecordService<R> {
    repo: Arc<R>,
}

impl<R> Clone for MatchRecordService<R> {
    fn clone(&self) -> Self {
        Self {
            repo: Arc::clone(&self.repo),
        }
    }
}

impl<R: PlayerMatchRecordRepository> MatchRecordService<R> {
    /// Create the service.
    pub const fn new(repo: Arc<R>) -> Self {
        Self { repo }
    }

    /// Reconcile one match (see [`MatchRecordReconciler`]).
    #[instrument(skip(self))]
    pub async fn reconcile_match(
        &self,
        match_id: TournamentMatchId,
        dry_run: bool,
    ) -> Result<MatchRecordsReconciliation, DomainError> {
        let mut results = self.repo.reconcile_matches(&[match_id], dry_run).await?;
        let result = results.pop().unwrap_or_default();
        if !dry_run && (result.added + result.changed + result.removed) > 0 {
            info!(
                match_id = %match_id,
                added = result.added,
                changed = result.changed,
                removed = result.removed,
                "Reconciled match records"
            );
        }
        Ok(result)
    }

    /// Reconcile several matches in one transaction (`dry_run`: report what
    /// would change, write nothing). Repair tooling.
    pub async fn reconcile_matches(
        &self,
        match_ids: &[TournamentMatchId],
        dry_run: bool,
    ) -> Result<Vec<MatchRecordsReconciliation>, DomainError> {
        self.repo.reconcile_matches(match_ids, dry_run).await
    }

    /// The match's credited players still owed its game stats.
    pub async fn pending_game_stats(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Vec<PlayerId>, DomainError> {
        self.repo.pending_game_stats(match_id).await
    }

    /// Recompute one player's record for one game from the ledger.
    pub async fn reconcile_player_record(
        &self,
        player_id: PlayerId,
        game_id: GameId,
        dry_run: bool,
    ) -> Result<PlayerRecordChange, DomainError> {
        self.repo
            .reconcile_player(player_id, game_id, dry_run)
            .await
    }

    /// Apply a match's cumulative game stats to a credited player once (see
    /// the repository: `calculate` maps the locked current stats to the new
    /// ones, `None` when there is nothing to apply yet).
    pub async fn apply_game_stats_once(
        &self,
        player_id: PlayerId,
        game_id: GameId,
        match_id: TournamentMatchId,
        calculate: &GameStatsCalculator<'_>,
    ) -> Result<bool, DomainError> {
        self.repo
            .apply_game_stats_once(player_id, game_id, match_id, calculate)
            .await
    }

    /// Preview a lineup rebuild from planned rows (see the repository).
    pub async fn preview_lineup_rebuild(
        &self,
        match_id: TournamentMatchId,
        plans: Vec<ReplaceDemoGameLineup>,
    ) -> Result<LineupRebuildPreview, DomainError> {
        self.repo.preview_lineup_rebuild(match_id, plans).await
    }

    /// Every match whose records could need reconciling.
    pub async fn list_reconcilable_matches(&self) -> Result<Vec<TournamentMatchId>, DomainError> {
        self.repo.list_reconcilable_matches().await
    }
}

#[async_trait]
impl<R: PlayerMatchRecordRepository> MatchRecordReconciler for MatchRecordService<R> {
    async fn reconcile_match_records(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<MatchRecordsReconciliation, DomainError> {
        self.reconcile_match(match_id, false).await
    }
}

/// Reconcile a match's records best-effort: the change that prompted it has
/// already happened, so a failure is logged (and the repair tooling or the
/// next change reconciles it), never returned.
pub async fn reconcile_best_effort(
    reconciler: Option<&Arc<dyn MatchRecordReconciler>>,
    match_id: TournamentMatchId,
) {
    let Some(reconciler) = reconciler else {
        return;
    };
    if let Err(e) = reconciler.reconcile_match_records(match_id).await {
        warn!(match_id = %match_id, error = %e, "Reconciling the match's player records failed");
    }
}
