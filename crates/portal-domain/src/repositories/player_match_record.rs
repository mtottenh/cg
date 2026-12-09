//! Repository trait for the per-match record ledger and the derived
//! profile counters (see [`crate::entities::player_match_record`]).

use async_trait::async_trait;
use portal_core::{DomainError, GameId, PlayerId, TournamentMatchId};

use crate::entities::player_match_record::{MatchRecordsReconciliation, PlayerRecordChange};

/// Ledger and derived-record persistence.
#[async_trait]
pub trait PlayerMatchRecordRepository: Send + Sync {
    /// Reconcile the ledger rows of each match with its current lineups and
    /// result ([`crate::entities::player_match_record::intended_match_records`])
    /// and recompute the record of every player whose rows were touched or
    /// who is credited, all in ONE transaction under each match's lineup
    /// lock (so a lineup written meanwhile is reconciled by its writer
    /// afterwards). `dry_run` rolls it back and reports what would change.
    /// Matches are processed in the order given; the result has one entry
    /// per match.
    async fn reconcile_matches(
        &self,
        match_ids: &[TournamentMatchId],
        dry_run: bool,
    ) -> Result<Vec<MatchRecordsReconciliation>, DomainError>;

    /// Recompute one player's record for one game from their ledger rows.
    async fn reconcile_player(
        &self,
        player_id: PlayerId,
        game_id: GameId,
        dry_run: bool,
    ) -> Result<PlayerRecordChange, DomainError>;

    /// Apply a match's cumulative `game_specific_stats` to a player once:
    /// only while the player's ledger row for the match has not had them
    /// applied yet. Returns whether they were applied. The JSON is a running
    /// total the game plugin computes from the previous value, so unlike the
    /// counters it is not re-derived.
    async fn apply_game_stats_once(
        &self,
        player_id: PlayerId,
        game_id: GameId,
        match_id: TournamentMatchId,
        stats: &serde_json::Value,
    ) -> Result<bool, DomainError>;

    /// Every match the ledger could need reconciling for: completed matches
    /// and matches with ledger rows, oldest completion first.
    async fn list_reconcilable_matches(&self) -> Result<Vec<TournamentMatchId>, DomainError>;
}
