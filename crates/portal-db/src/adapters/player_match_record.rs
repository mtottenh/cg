//! Record ledger adapter: reconciles `player_match_stats_applied` with each
//! match's lineups and result, and derives the profile counters from it.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use portal_core::types::{TournamentKind, TournamentMatchStatus};
use portal_core::{DomainError, GameId, PlayerId, TournamentMatchId, TournamentRegistrationId};
use portal_domain::entities::player_match_record::{
    CreditedSide, IntendedRecords, LedgerEntry, LineupRebuildPreview, LineupRowChange,
    MatchOutcome, MatchRecord, MatchRecordFacts, MatchRecordsReconciliation, PlayerRecord,
    PlayerRecordChange, derive_player_record, intended_match_records, players_on_both_sides,
};
use portal_domain::repositories::match_lineup::ReplaceDemoGameLineup;
use portal_domain::repositories::player_match_record::{
    GameStatsCalculator, PlayerMatchRecordRepository,
};
use sqlx::{Postgres, Transaction};
use tracing::warn;
use uuid::Uuid;

use crate::DbPool;
use crate::adapters::match_lineup::{
    credited_lineup_players, lock_match_demo_lineups, prune_demo_games_in_tx, write_demo_game_in_tx,
};

/// PostgreSQL implementation of [`PlayerMatchRecordRepository`].
#[derive(Clone)]
pub struct PgPlayerMatchRecordRepository {
    pool: DbPool,
}

impl PgPlayerMatchRecordRepository {
    /// Create the repository.
    #[must_use]
    pub const fn new(pool: DbPool) -> Self {
        Self { pool }
    }
}

fn internal(e: sqlx::Error) -> DomainError {
    DomainError::Internal(e.to_string())
}

type Tx<'a> = Transaction<'a, Postgres>;

/// A match's ledger row: (player, registration, outcome, completion time,
/// voided).
type LedgerRow = (
    Uuid,
    Option<Uuid>,
    Option<String>,
    Option<DateTime<Utc>>,
    bool,
);

/// The match's facts, read inside the transaction (after its lock).
async fn load_facts(
    tx: &mut Tx<'_>,
    match_id: TournamentMatchId,
) -> Result<Option<MatchRecordFacts>, DomainError> {
    #[allow(clippy::type_complexity)]
    let row: Option<(
        String,
        Option<Uuid>,
        Option<Uuid>,
        Option<DateTime<Utc>>,
        Option<Uuid>,
        Option<Uuid>,
        Uuid,
        String,
    )> = sqlx::query_as(
        r"
        SELECT m.status, m.winner_registration_id, m.loser_registration_id, m.completed_at,
               m.participant1_registration_id, m.participant2_registration_id,
               t.game_id, t.kind
        FROM tournament_matches m
        JOIN tournaments t ON t.id = m.tournament_id
        WHERE m.id = $1
        ",
    )
    .bind(match_id.as_uuid())
    .fetch_optional(&mut **tx)
    .await
    .map_err(internal)?;
    let Some((status, winner, loser, completed_at, p1, p2, game_id, kind)) = row else {
        return Ok(None);
    };

    let mut sides = Vec::new();
    for reg in [p1, p2].into_iter().flatten() {
        let registration_id = TournamentRegistrationId::from(reg);
        let mut players = credited_lineup_players(&mut **tx, match_id, registration_id).await?;
        if players.is_empty() {
            // No lineup: an individual registration's own player.
            let own: Option<Uuid> =
                sqlx::query_scalar("SELECT player_id FROM tournament_registrations WHERE id = $1")
                    .bind(reg)
                    .fetch_optional(&mut **tx)
                    .await
                    .map_err(internal)?
                    .flatten();
            players.extend(own.map(PlayerId::from));
        }
        sides.push(CreditedSide {
            registration_id,
            players,
        });
    }

    Ok(Some(MatchRecordFacts {
        match_id,
        game_id: GameId::from(game_id),
        status: TournamentMatchStatus::from_str(&status)
            .map_err(|e| DomainError::internal(format!("match {match_id} status: {e}")))?,
        is_pug: TournamentKind::from_str(&kind).is_ok_and(|k| k == TournamentKind::Pug),
        winner_registration_id: winner.map(TournamentRegistrationId::from),
        loser_registration_id: loser.map(TournamentRegistrationId::from),
        completed_at,
        sides,
    }))
}

/// Lock the players' profile rows for `game_id` (creating missing ones), in
/// player order so concurrent reconciliations cannot deadlock, and return
/// each record as it is now.
async fn lock_profiles(
    tx: &mut Tx<'_>,
    game_id: GameId,
    players: &BTreeSet<Uuid>,
) -> Result<BTreeMap<Uuid, PlayerRecord>, DomainError> {
    let ids: Vec<Uuid> = players.iter().copied().collect();
    sqlx::query(
        r"
        INSERT INTO player_game_profiles (player_id, game_id)
        SELECT p, $2 FROM UNNEST($1::uuid[]) AS p
        ORDER BY p
        ON CONFLICT (player_id, game_id) DO NOTHING
        ",
    )
    .bind(&ids)
    .bind(game_id.as_uuid())
    .execute(&mut **tx)
    .await
    .map_err(internal)?;
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        Uuid,
        i32,
        i32,
        i32,
        i32,
        i32,
        i32,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
    )> = sqlx::query_as(
        r"
        SELECT player_id, matches_played, wins, losses, draws, win_streak, best_win_streak,
               first_match_at, last_match_at
        FROM player_game_profiles
        WHERE game_id = $2 AND player_id = ANY($1)
        ORDER BY player_id
        FOR UPDATE
        ",
    )
    .bind(&ids)
    .bind(game_id.as_uuid())
    .fetch_all(&mut **tx)
    .await
    .map_err(internal)?;
    Ok(rows
        .into_iter()
        .map(|(p, mp, w, l, d, ws, bws, first, last)| {
            (
                p,
                PlayerRecord {
                    matches_played: mp,
                    wins: w,
                    losses: l,
                    draws: d,
                    win_streak: ws,
                    best_win_streak: bws,
                    first_match_at: first,
                    last_match_at: last,
                },
            )
        })
        .collect())
}

/// Recompute one player's record for `game_id` from their ledger rows and
/// write it to the (locked) profile row.
async fn recompute_player(
    tx: &mut Tx<'_>,
    player_id: Uuid,
    game_id: GameId,
) -> Result<PlayerRecord, DomainError> {
    let rows: Vec<(Uuid, Option<String>, DateTime<Utc>)> = sqlx::query_as(
        r"
        SELECT a.match_id, a.outcome, COALESCE(a.match_completed_at, a.applied_at)
        FROM player_match_stats_applied a
        JOIN tournament_matches m ON m.id = a.match_id
        JOIN tournaments t ON t.id = m.tournament_id
        WHERE a.player_id = $1 AND t.game_id = $2 AND a.voided_at IS NULL
        ",
    )
    .bind(player_id)
    .bind(game_id.as_uuid())
    .fetch_all(&mut **tx)
    .await
    .map_err(internal)?;
    let entries: Vec<LedgerEntry> = rows
        .into_iter()
        .map(|(match_id, outcome, at)| LedgerEntry {
            match_id: TournamentMatchId::from(match_id),
            outcome: outcome
                .as_deref()
                .and_then(|o| MatchOutcome::from_str(o).ok()),
            at,
        })
        .collect();
    let record = derive_player_record(&entries);
    sqlx::query(
        r"
        UPDATE player_game_profiles SET
            matches_played = $3,
            wins = $4,
            losses = $5,
            draws = $6,
            win_streak = $7,
            best_win_streak = $8,
            first_match_at = $9,
            last_match_at = $10,
            updated_at = NOW()
        WHERE player_id = $1 AND game_id = $2
        ",
    )
    .bind(player_id)
    .bind(game_id.as_uuid())
    .bind(record.matches_played)
    .bind(record.wins)
    .bind(record.losses)
    .bind(record.draws)
    .bind(record.win_streak)
    .bind(record.best_win_streak)
    .bind(record.first_match_at)
    .bind(record.last_match_at)
    .execute(&mut **tx)
    .await
    .map_err(internal)?;
    Ok(record)
}

/// The match's demo-lineup slots: (player, map) -> registration.
async fn demo_slots(
    tx: &mut Tx<'_>,
    match_id: TournamentMatchId,
) -> Result<BTreeMap<(Uuid, Option<i32>), Uuid>, DomainError> {
    let rows: Vec<(Uuid, Option<i32>, Uuid)> = sqlx::query_as(
        r"
        SELECT mlp.player_id, mlp.game_number, ml.registration_id
        FROM match_lineup_players mlp
        JOIN match_lineups ml ON ml.id = mlp.lineup_id
        WHERE ml.match_id = $1 AND mlp.source = 'demo'
        ORDER BY ml.registration_id
        ",
    )
    .bind(match_id.as_uuid())
    .fetch_all(&mut **tx)
    .await
    .map_err(internal)?;
    Ok(rows.into_iter().map(|(p, g, r)| ((p, g), r)).collect())
}

/// Reconcile one match inside `tx`.
async fn reconcile_in_tx(
    tx: &mut Tx<'_>,
    match_id: TournamentMatchId,
) -> Result<MatchRecordsReconciliation, DomainError> {
    // The lineup lock: a lineup write of this match either committed before
    // this reads it, or reconciles again after it commits.
    lock_match_demo_lineups(tx, match_id).await?;
    let mut result = MatchRecordsReconciliation {
        match_id: Some(match_id),
        ..Default::default()
    };
    let Some(facts) = load_facts(tx, match_id).await? else {
        // A deleted match takes its ledger rows with it (cascade).
        return Ok(result);
    };
    let IntendedRecords::Set(intended) = intended_match_records(&facts) else {
        result.left_alone = true;
        return Ok(result);
    };
    for player in players_on_both_sides(&facts) {
        warn!(match_id = %match_id, player_id = %player,
            "Player is in both sides' lineups; credited with neither outcome");
    }

    let existing: Vec<LedgerRow> = sqlx::query_as(
        r"
            SELECT player_id, registration_id, outcome, match_completed_at,
                   voided_at IS NOT NULL
            FROM player_match_stats_applied
            WHERE match_id = $1
            FOR UPDATE
            ",
    )
    .bind(match_id.as_uuid())
    .fetch_all(&mut **tx)
    .await
    .map_err(internal)?;

    let want: BTreeMap<Uuid, &MatchRecord> = intended
        .iter()
        .map(|r| (r.player_id.as_uuid(), r))
        .collect();
    // Players whose rows change: a live row no longer intended, an intended
    // player without a live row, or a live row whose record differs.
    let mut affected: BTreeSet<Uuid> = BTreeSet::new();
    for (player, _, _, _, voided) in &existing {
        if !*voided || want.contains_key(player) {
            affected.insert(*player);
        }
    }
    affected.extend(want.keys().copied());
    if affected.is_empty() {
        return Ok(result);
    }
    let before = lock_profiles(tx, facts.game_id, &affected).await?;

    for (player, registration, outcome, completed_at, voided) in &existing {
        match want.get(player) {
            None if *voided => {}
            None => {
                // Never deleted: the row keeps its game_stats_applied_at, so
                // a replayed result reviving it does not apply the game
                // stats a second time.
                sqlx::query(
                    "UPDATE player_match_stats_applied SET voided_at = NOW() \
                     WHERE match_id = $1 AND player_id = $2",
                )
                .bind(match_id.as_uuid())
                .bind(player)
                .execute(&mut **tx)
                .await
                .map_err(internal)?;
                result.removed += 1;
            }
            Some(r) => {
                let same_record = *registration == Some(r.registration_id.as_uuid())
                    && outcome.as_deref() == Some(r.outcome.as_str());
                if *voided || !same_record || *completed_at != facts.completed_at {
                    sqlx::query(
                        r"
                        UPDATE player_match_stats_applied
                        SET registration_id = $3, outcome = $4, match_completed_at = $5,
                            voided_at = NULL
                        WHERE match_id = $1 AND player_id = $2
                        ",
                    )
                    .bind(match_id.as_uuid())
                    .bind(player)
                    .bind(r.registration_id.as_uuid())
                    .bind(r.outcome.as_str())
                    .bind(facts.completed_at)
                    .execute(&mut **tx)
                    .await
                    .map_err(internal)?;
                    // A backfilled row learning its completion time is not
                    // a change of record.
                    if *voided {
                        result.added += 1;
                    } else if !same_record {
                        result.changed += 1;
                    }
                }
            }
        }
    }
    let had: BTreeSet<Uuid> = existing.iter().map(|(p, ..)| *p).collect();
    for r in &intended {
        if had.contains(&r.player_id.as_uuid()) {
            continue;
        }
        sqlx::query(
            r"
            INSERT INTO player_match_stats_applied
                (player_id, match_id, registration_id, outcome, match_completed_at)
            VALUES ($1, $2, $3, $4, $5)
            ",
        )
        .bind(r.player_id.as_uuid())
        .bind(match_id.as_uuid())
        .bind(r.registration_id.as_uuid())
        .bind(r.outcome.as_str())
        .bind(facts.completed_at)
        .execute(&mut **tx)
        .await
        .map_err(internal)?;
        result.added += 1;
    }

    for player in &affected {
        let after = recompute_player(tx, *player, facts.game_id).await?;
        result.players.push(PlayerRecordChange {
            player_id: PlayerId::from(*player),
            game_id: facts.game_id,
            before: before.get(player).copied().unwrap_or_default(),
            after,
        });
    }
    result.records = intended;
    Ok(result)
}

#[async_trait]
impl PlayerMatchRecordRepository for PgPlayerMatchRecordRepository {
    async fn reconcile_matches(
        &self,
        match_ids: &[TournamentMatchId],
        dry_run: bool,
    ) -> Result<Vec<MatchRecordsReconciliation>, DomainError> {
        let mut results = Vec::with_capacity(match_ids.len());
        if dry_run {
            // One transaction, rolled back: the preview shows the combined
            // effect on a player of several matches. It holds every match's
            // locks until the end, so a live reconciliation can deadlock with
            // it; Postgres then aborts one of them (re-run the preview).
            let mut tx = self.pool.begin().await.map_err(internal)?;
            for &match_id in match_ids {
                results.push(reconcile_in_tx(&mut tx, match_id).await?);
            }
            tx.rollback().await.map_err(internal)?;
        } else {
            // Each match in its own transaction, in the usual lock order
            // (match lineup lock, its ledger rows, its players' profiles).
            for &match_id in match_ids {
                let mut tx = self.pool.begin().await.map_err(internal)?;
                results.push(reconcile_in_tx(&mut tx, match_id).await?);
                tx.commit().await.map_err(internal)?;
            }
        }
        Ok(results)
    }

    async fn pending_game_stats(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Vec<PlayerId>, DomainError> {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            r"
            SELECT player_id FROM player_match_stats_applied
            WHERE match_id = $1 AND voided_at IS NULL AND game_stats_applied_at IS NULL
            ORDER BY player_id
            ",
        )
        .bind(match_id.as_uuid())
        .fetch_all(&self.pool)
        .await
        .map_err(internal)?;
        Ok(ids.into_iter().map(PlayerId::from).collect())
    }

    async fn reconcile_player(
        &self,
        player_id: PlayerId,
        game_id: GameId,
        dry_run: bool,
    ) -> Result<PlayerRecordChange, DomainError> {
        let mut tx = self.pool.begin().await.map_err(internal)?;
        let players = BTreeSet::from([player_id.as_uuid()]);
        let before = lock_profiles(&mut tx, game_id, &players).await?;
        let after = recompute_player(&mut tx, player_id.as_uuid(), game_id).await?;
        if dry_run {
            tx.rollback().await.map_err(internal)?;
        } else {
            tx.commit().await.map_err(internal)?;
        }
        Ok(PlayerRecordChange {
            player_id,
            game_id,
            before: before
                .get(&player_id.as_uuid())
                .copied()
                .unwrap_or_default(),
            after,
        })
    }

    async fn apply_game_stats_once(
        &self,
        player_id: PlayerId,
        game_id: GameId,
        match_id: TournamentMatchId,
        calculate: &GameStatsCalculator<'_>,
    ) -> Result<bool, DomainError> {
        let mut tx = self.pool.begin().await.map_err(internal)?;
        // The reconciliation's lock order: match lineup lock, ledger row,
        // profile.
        lock_match_demo_lineups(&mut tx, match_id).await?;
        let owed: Option<i32> = sqlx::query_scalar(
            r"
            SELECT 1 FROM player_match_stats_applied
            WHERE player_id = $1 AND match_id = $2 AND game_stats_applied_at IS NULL
              AND voided_at IS NULL
            FOR UPDATE
            ",
        )
        .bind(player_id.as_uuid())
        .bind(match_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .map_err(internal)?;
        if owed.is_none() {
            return Ok(false);
        }
        let mut one = BTreeSet::new();
        one.insert(player_id.as_uuid());
        lock_profiles(&mut tx, game_id, &one).await?;
        let existing: Option<serde_json::Value> = sqlx::query_scalar(
            "SELECT game_specific_stats FROM player_game_profiles \
             WHERE player_id = $1 AND game_id = $2",
        )
        .bind(player_id.as_uuid())
        .bind(game_id.as_uuid())
        .fetch_one(&mut *tx)
        .await
        .map_err(internal)?;
        let Some(stats) = calculate(&existing.unwrap_or_default()) else {
            // Nothing to add yet: left unapplied, for a later
            // reconciliation (e.g. after the demo is linked).
            return Ok(false);
        };
        sqlx::query(
            r"
            UPDATE player_game_profiles SET game_specific_stats = $3, updated_at = NOW()
            WHERE player_id = $1 AND game_id = $2
            ",
        )
        .bind(player_id.as_uuid())
        .bind(game_id.as_uuid())
        .bind(&stats)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
        sqlx::query(
            "UPDATE player_match_stats_applied SET game_stats_applied_at = NOW() \
             WHERE player_id = $1 AND match_id = $2",
        )
        .bind(player_id.as_uuid())
        .bind(match_id.as_uuid())
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
        tx.commit().await.map_err(internal)?;
        Ok(true)
    }

    async fn preview_lineup_rebuild(
        &self,
        match_id: TournamentMatchId,
        plans: Vec<ReplaceDemoGameLineup>,
    ) -> Result<LineupRebuildPreview, DomainError> {
        let mut tx = self.pool.begin().await.map_err(internal)?;
        lock_match_demo_lineups(&mut tx, match_id).await?;
        let before = demo_slots(&mut tx, match_id).await?;
        for plan in &plans {
            write_demo_game_in_tx(&mut tx, plan, false).await?;
        }
        prune_demo_games_in_tx(&mut tx, match_id).await?;
        let after = demo_slots(&mut tx, match_id).await?;
        let records = reconcile_in_tx(&mut tx, match_id).await?;
        tx.rollback().await.map_err(internal)?;

        let mut keys: BTreeSet<(Uuid, Option<i32>)> = before.keys().copied().collect();
        keys.extend(after.keys().copied());
        let lineup = keys
            .into_iter()
            .filter_map(|key| {
                let (b, a) = (before.get(&key).copied(), after.get(&key).copied());
                (b != a).then(|| LineupRowChange {
                    player_id: PlayerId::from(key.0),
                    game_number: key.1,
                    before: b.map(TournamentRegistrationId::from),
                    after: a.map(TournamentRegistrationId::from),
                })
            })
            .collect();
        Ok(LineupRebuildPreview { lineup, records })
    }

    async fn list_reconcilable_matches(&self) -> Result<Vec<TournamentMatchId>, DomainError> {
        let ids: Vec<Uuid> = sqlx::query_scalar(
            r"
            SELECT m.id
            FROM tournament_matches m
            WHERE m.status = 'completed'
               OR EXISTS (SELECT 1 FROM player_match_stats_applied a WHERE a.match_id = m.id)
            ORDER BY m.completed_at NULLS LAST, m.id
            ",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(internal)?;
        Ok(ids.into_iter().map(TournamentMatchId::from).collect())
    }
}
