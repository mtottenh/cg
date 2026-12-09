//! Repository trait for the per-match record ledger and the derived
//! profile counters (see [`crate::entities::player_match_record`]).

use async_trait::async_trait;
use portal_core::{DomainError, GameId, PlayerId, TournamentMatchId};

use crate::entities::player_match_record::{
    LineupRebuildPreview, MatchRecordsReconciliation, PlayerRecordChange,
};
use crate::repositories::match_lineup::ReplaceDemoGameLineup;

/// Ledger and derived-record persistence.
/// Maps a profile's current `game_specific_stats` to the stats after a
/// match (`None`: nothing to apply yet).
pub type GameStatsCalculator<'a> =
    dyn for<'v> Fn(&'v serde_json::Value) -> Option<serde_json::Value> + Send + Sync + 'a;

#[async_trait]
pub trait PlayerMatchRecordRepository: Send + Sync {
    /// Reconcile the ledger rows of each match with its current lineups and
    /// result ([`crate::entities::player_match_record::intended_match_records`])
    /// and recompute the record of every player whose rows changed. Each
    /// match runs in its own transaction under its lineup lock (so a lineup
    /// written meanwhile is reconciled by its writer afterwards). Rows are
    /// never deleted: a row no longer intended is voided and revived when it
    /// is intended again. `dry_run` runs all of them in one transaction it
    /// rolls back, reporting the combined change. One result per match, in
    /// the order given.
    async fn reconcile_matches(
        &self,
        match_ids: &[TournamentMatchId],
        dry_run: bool,
    ) -> Result<Vec<MatchRecordsReconciliation>, DomainError>;

    /// The match's credited players whose game stats have not been applied
    /// (live ledger rows with no `game_stats_applied_at`).
    async fn pending_game_stats(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Vec<PlayerId>, DomainError>;

    /// Recompute one player's record for one game from their ledger rows.
    async fn reconcile_player(
        &self,
        player_id: PlayerId,
        game_id: GameId,
        dry_run: bool,
    ) -> Result<PlayerRecordChange, DomainError>;

    /// Apply a match's cumulative `game_specific_stats` to a player once:
    /// only while the player's live ledger row for the match has not had them
    /// applied yet. `calculate` gets the profile's current stats, read
    /// locked in the same transaction that writes the result (so two
    /// matches' catch-ups for one player cannot lose one another's), and
    /// returns the new stats, or `None` when it has nothing to add (no demo
    /// data yet): the row then stays unapplied for a later reconciliation.
    /// Locks in the usual order: the match's lineup lock, its ledger row,
    /// the profile. Returns whether stats were applied. The JSON is a running
    /// total the game plugin computes from the previous value, so unlike the
    /// counters it is not re-derived.
    async fn apply_game_stats_once(
        &self,
        player_id: PlayerId,
        game_id: GameId,
        match_id: TournamentMatchId,
        calculate: &GameStatsCalculator<'_>,
    ) -> Result<bool, DomainError>;

    /// Preview a rebuild of the match's demo lineups: write `plans` (each
    /// map's planned rows, as the rebuild would), prune maps no link stands
    /// for, reconcile the match's records — all in one transaction that is
    /// rolled back. Reports the lineup rows and records that would change.
    async fn preview_lineup_rebuild(
        &self,
        match_id: TournamentMatchId,
        plans: Vec<ReplaceDemoGameLineup>,
    ) -> Result<LineupRebuildPreview, DomainError>;

    /// Every match the ledger could need reconciling for: completed matches
    /// and matches with ledger rows, oldest completion first.
    async fn list_reconcilable_matches(&self) -> Result<Vec<TournamentMatchId>, DomainError>;
}
