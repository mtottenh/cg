//! Match lineup repository adapter.

use crate::DbPool;
use crate::entities::{MatchLineupPlayerRow, MatchLineupRow};
use async_trait::async_trait;
use portal_core::types::{LineupSource, LineupStatus, ParticipationStatus};
use portal_core::{
    DomainError, MatchLineupId, MatchLineupPlayerId, PlayerId, TournamentMatchId,
    TournamentRegistrationId, UserId,
};
use portal_domain::entities::match_lineup::{
    DeclareLineupCommand, MatchLineup, MatchLineupPlayer, MatchLineupWithPlayers,
};
use portal_domain::repositories::match_lineup::{
    MatchLineupRepository, MaterializeDemoLineup, ReplaceDemoGameLineup,
};

/// Serialize writers of one match's demo lineup rows and map-numbered demo
/// links (map replaces, the rebuild's prune, auto-link numbering) for the
/// rest of the transaction. Under READ COMMITTED,
/// two replaces of one map could otherwise interleave their delete and
/// inserts.
pub(crate) async fn lock_match_demo_lineups(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    match_id: TournamentMatchId,
) -> Result<(), DomainError> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('match_demo_lineups:' || $1::text, 0))",
    )
    .bind(match_id.as_uuid())
    .execute(&mut **tx)
    .await
    .map_err(|e| DomainError::Internal(e.to_string()))?;
    Ok(())
}

/// The players credited for one registration of a match: those of the
/// single most authoritative lineup source present (demo, admin, evidence,
/// declared). The completion's stats step and the record reconciliation
/// share this definition.
pub(crate) async fn credited_lineup_players<'e, E>(
    executor: E,
    match_id: TournamentMatchId,
    registration_id: TournamentRegistrationId,
) -> Result<Vec<PlayerId>, DomainError>
where
    E: sqlx::PgExecutor<'e>,
{
    let ids = sqlx::query_scalar::<_, uuid::Uuid>(
        r"
            SELECT DISTINCT mlp.player_id
            FROM match_lineup_players mlp
            JOIN match_lineups ml ON ml.id = mlp.lineup_id
            WHERE ml.match_id = $1
              AND ml.registration_id = $2
              AND mlp.source = (
                SELECT mlp2.source
                FROM match_lineup_players mlp2
                JOIN match_lineups ml2 ON ml2.id = mlp2.lineup_id
                WHERE ml2.match_id = $1 AND ml2.registration_id = $2
                ORDER BY CASE mlp2.source
                    WHEN 'demo' THEN 1
                    WHEN 'admin' THEN 2
                    WHEN 'evidence' THEN 3
                    WHEN 'declared' THEN 4
                    ELSE 5
                END
                LIMIT 1
              )
            ",
    )
    .bind(match_id.as_uuid())
    .bind(registration_id.as_uuid())
    .fetch_all(executor)
    .await
    .map_err(|e| DomainError::Internal(e.to_string()))?;
    Ok(ids.into_iter().map(PlayerId::from).collect())
}

/// Write one map's demo rows (see [`ReplaceDemoGameLineup`]) inside `tx`,
/// under the match's lineup lock. With `check_links`, a numbered map is
/// written only while its links are still `cmd.demo_ids` (`Ok(false)`
/// otherwise). The caller commits.
pub(crate) async fn write_demo_game_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    cmd: &ReplaceDemoGameLineup,
    check_links: bool,
) -> Result<bool, DomainError> {
    let internal = |e: sqlx::Error| DomainError::Internal(e.to_string());
    lock_match_demo_lineups(tx, cmd.match_id).await?;

    // A numbered map is written only from ALL of its demos: if its links
    // changed since the caller read them, refuse (the caller re-reads).
    if let Some(game_number) = cmd.game_number.filter(|_| check_links) {
        let mut linked: Vec<uuid::Uuid> = sqlx::query_scalar(
            "SELECT demo_id FROM demo_match_links WHERE match_id = $1 AND game_number = $2",
        )
        .bind(cmd.match_id.as_uuid())
        .bind(game_number)
        .fetch_all(&mut **tx)
        .await
        .map_err(internal)?;
        let mut expected: Vec<uuid::Uuid> = cmd
            .demo_ids
            .iter()
            .map(portal_core::DemoId::as_uuid)
            .collect();
        linked.sort_unstable();
        expected.sort_unstable();
        expected.dedup();
        if linked != expected {
            return Ok(false);
        }
    }

    // A numbered map is replaced for every side, not only the sides
    // being written: a player who moved side, or a side left with
    // nobody, must not keep a stale row. Unnumbered rows (`NULL`: an
    // auto-link whose map is unknown) are never deleted here: several
    // demos of one match can share `NULL`, and replacing would let each
    // erase the others. They are only added to.
    if cmd.game_number.is_some() {
        sqlx::query(
            r"DELETE FROM match_lineup_players mlp
              USING match_lineups ml
              WHERE ml.id = mlp.lineup_id AND ml.match_id = $1
                AND mlp.source = 'demo'
                AND mlp.game_number = $2",
        )
        .bind(cmd.match_id.as_uuid())
        .bind(cmd.game_number)
        .execute(&mut **tx)
        .await
        .map_err(internal)?;
    }

    for (registration_id, players) in &cmd.sides {
        if players.is_empty() {
            continue;
        }
        // A demo lands after the match is played, so a new container is
        // locked (opponent-visible) on creation.
        let lineup_id: uuid::Uuid = sqlx::query_scalar(
            r"
            INSERT INTO match_lineups (match_id, registration_id, status, locked_at, updated_at)
            VALUES ($1, $2, 'locked', NOW(), NOW())
            ON CONFLICT (match_id, registration_id) DO UPDATE
            SET updated_at = NOW()
            RETURNING id
            ",
        )
        .bind(cmd.match_id.as_uuid())
        .bind(registration_id.as_uuid())
        .fetch_one(&mut **tx)
        .await
        .map_err(internal)?;

        for p in players {
            // The unique key treats NULL game numbers as distinct, so an
            // unnumbered row is skipped explicitly when already there.
            sqlx::query(
                r"
                INSERT INTO match_lineup_players
                    (lineup_id, player_id, source, game_number, is_substitute,
                     was_rostered, participation_status)
                SELECT $1, $2, 'demo', $3, $4, $5, $6
                WHERE NOT EXISTS (
                    SELECT 1 FROM match_lineup_players
                    WHERE lineup_id = $1 AND player_id = $2 AND source = 'demo'
                      AND game_number IS NOT DISTINCT FROM $3
                )
                ON CONFLICT (lineup_id, player_id, game_number, source) DO NOTHING
                ",
            )
            .bind(lineup_id)
            .bind(p.player_id.as_uuid())
            .bind(cmd.game_number)
            // Authoritative: a demo player not on the roster is a substitute.
            .bind(!p.was_rostered)
            .bind(p.was_rostered)
            .bind(p.participation_status.to_string())
            .execute(&mut **tx)
            .await
            .map_err(internal)?;
        }
    }

    Ok(true)
}

/// Delete the match's demo rows of maps no link stands for, inside `tx`
/// under the match's lineup lock (the links are read under it, so a link
/// created while a rebuild ran keeps its rows). The caller commits.
pub(crate) async fn prune_demo_games_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    match_id: TournamentMatchId,
) -> Result<u64, DomainError> {
    lock_match_demo_lineups(tx, match_id).await?;
    let result = sqlx::query(
        r"DELETE FROM match_lineup_players mlp
          USING match_lineups ml
          WHERE ml.id = mlp.lineup_id AND ml.match_id = $1
            AND mlp.source = 'demo'
            AND NOT EXISTS (
                SELECT 1 FROM demo_match_links l
                WHERE l.match_id = ml.match_id
                  AND l.game_number IS NOT DISTINCT FROM mlp.game_number
            )",
    )
    .bind(match_id.as_uuid())
    .execute(&mut **tx)
    .await
    .map_err(|e| DomainError::Internal(e.to_string()))?;
    Ok(result.rows_affected())
}

// =============================================================================
// Type Conversions
// =============================================================================

impl From<MatchLineupRow> for MatchLineup {
    fn from(row: MatchLineupRow) -> Self {
        Self {
            id: MatchLineupId::from(row.id),
            match_id: TournamentMatchId::from(row.match_id),
            registration_id: TournamentRegistrationId::from(row.registration_id),
            status: row.status.parse().unwrap_or(LineupStatus::Draft),
            declared_by: row.declared_by.map(UserId::from),
            declared_at: row.declared_at,
            locked_at: row.locked_at,
            short_handed: row.short_handed,
            notes: row.notes,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

impl From<MatchLineupPlayerRow> for MatchLineupPlayer {
    fn from(row: MatchLineupPlayerRow) -> Self {
        Self {
            id: MatchLineupPlayerId::from(row.id),
            lineup_id: MatchLineupId::from(row.lineup_id),
            player_id: PlayerId::from(row.player_id),
            source: row.source.parse().unwrap_or(LineupSource::Declared),
            game_number: row.game_number,
            is_substitute: row.is_substitute,
            was_rostered: row.was_rostered,
            participation_status: row
                .participation_status
                .parse()
                .unwrap_or(ParticipationStatus::Confirmed),
            created_at: row.created_at,
        }
    }
}

// =============================================================================
// Repository Adapter
// =============================================================================

/// `PostgreSQL` implementation of the domain `MatchLineupRepository` trait.
#[derive(Clone)]
pub struct PgMatchLineupRepository {
    pool: DbPool,
}

impl PgMatchLineupRepository {
    /// Create a new `PostgreSQL` match lineup repository.
    #[must_use]
    pub const fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    async fn fetch_players(
        &self,
        lineup_id: MatchLineupId,
    ) -> Result<Vec<MatchLineupPlayer>, DomainError> {
        let rows = sqlx::query_as::<_, MatchLineupPlayerRow>(
            r"SELECT * FROM match_lineup_players WHERE lineup_id = $1
              ORDER BY game_number NULLS FIRST, created_at",
        )
        .bind(lineup_id.as_uuid())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;
        Ok(rows.into_iter().map(MatchLineupPlayer::from).collect())
    }
}

#[async_trait]
impl MatchLineupRepository for PgMatchLineupRepository {
    async fn declare(&self, cmd: DeclareLineupCommand) -> Result<MatchLineup, DomainError> {
        let status = if cmd.submit {
            LineupStatus::Submitted
        } else {
            LineupStatus::Draft
        };

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;

        // Upsert the lineup container. A locked lineup is protected by the
        // service; the WHERE guard here refuses to overwrite a lock defensively.
        let lineup = sqlx::query_as::<_, MatchLineupRow>(
            r"
            INSERT INTO match_lineups
                (match_id, registration_id, status, declared_by, declared_at,
                 short_handed, notes, updated_at)
            VALUES ($1, $2, $3, $4, NOW(), $5, $6, NOW())
            ON CONFLICT (match_id, registration_id) DO UPDATE
            SET status       = EXCLUDED.status,
                declared_by  = EXCLUDED.declared_by,
                declared_at  = NOW(),
                short_handed = EXCLUDED.short_handed,
                notes        = EXCLUDED.notes,
                updated_at   = NOW()
            WHERE match_lineups.locked_at IS NULL
            RETURNING *
            ",
        )
        .bind(cmd.match_id.as_uuid())
        .bind(cmd.registration_id.as_uuid())
        .bind(status.to_string())
        .bind(cmd.declared_by.as_uuid())
        .bind(cmd.short_handed)
        .bind(cmd.notes.as_deref())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?
        .ok_or_else(|| {
            DomainError::InvalidState("Lineup is locked and can no longer be edited".to_string())
        })?;

        let lineup_id = lineup.id;

        // Replace the provisional (declared) rows only. Demo/evidence/admin rows
        // are authoritative and must not be touched by a re-declaration.
        sqlx::query(
            "DELETE FROM match_lineup_players WHERE lineup_id = $1 AND source = 'declared'",
        )
        .bind(lineup_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        for p in &cmd.players {
            sqlx::query(
                r"
                INSERT INTO match_lineup_players
                    (lineup_id, player_id, source, game_number, is_substitute,
                     was_rostered, participation_status)
                VALUES ($1, $2, 'declared', NULL, $3, $4, $5)
                ",
            )
            .bind(lineup_id)
            .bind(p.player_id.as_uuid())
            // A declared non-rostered player is provisionally a substitute.
            .bind(!p.was_rostered)
            .bind(p.was_rostered)
            .bind(p.participation_status.to_string())
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                if let sqlx::Error::Database(ref db_err) = e
                    && db_err.constraint().is_some()
                {
                    return DomainError::Conflict(
                        "Duplicate player in declared lineup".to_string(),
                    );
                }
                DomainError::Internal(e.to_string())
            })?;
        }

        tx.commit()
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(MatchLineup::from(lineup))
    }

    async fn find_by_match_registration(
        &self,
        match_id: TournamentMatchId,
        registration_id: TournamentRegistrationId,
    ) -> Result<Option<MatchLineup>, DomainError> {
        let row = sqlx::query_as::<_, MatchLineupRow>(
            "SELECT * FROM match_lineups WHERE match_id = $1 AND registration_id = $2",
        )
        .bind(match_id.as_uuid())
        .bind(registration_id.as_uuid())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;
        Ok(row.map(MatchLineup::from))
    }

    async fn list_for_match(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Vec<MatchLineupWithPlayers>, DomainError> {
        let lineups = sqlx::query_as::<_, MatchLineupRow>(
            "SELECT * FROM match_lineups WHERE match_id = $1 ORDER BY created_at",
        )
        .bind(match_id.as_uuid())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        let mut out = Vec::with_capacity(lineups.len());
        for row in lineups {
            let lineup = MatchLineup::from(row);
            let players = self.fetch_players(lineup.id).await?;
            out.push(MatchLineupWithPlayers { lineup, players });
        }
        Ok(out)
    }

    async fn get_with_players(
        &self,
        id: MatchLineupId,
    ) -> Result<Option<MatchLineupWithPlayers>, DomainError> {
        let row = sqlx::query_as::<_, MatchLineupRow>("SELECT * FROM match_lineups WHERE id = $1")
            .bind(id.as_uuid())
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;
        let Some(row) = row else { return Ok(None) };
        let lineup = MatchLineup::from(row);
        let players = self.fetch_players(lineup.id).await?;
        Ok(Some(MatchLineupWithPlayers { lineup, players }))
    }

    async fn lock_for_match(&self, match_id: TournamentMatchId) -> Result<u64, DomainError> {
        let res = sqlx::query(
            r"
            UPDATE match_lineups
            SET status = 'locked', locked_at = COALESCE(locked_at, NOW()), updated_at = NOW()
            WHERE match_id = $1 AND status <> 'locked'
            ",
        )
        .bind(match_id.as_uuid())
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;
        Ok(res.rows_affected())
    }

    async fn materialize_demo(
        &self,
        cmd: MaterializeDemoLineup,
    ) -> Result<MatchLineup, DomainError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;
        lock_match_demo_lineups(&mut tx, cmd.match_id).await?;

        // Ensure a lineup container exists. A demo lands after the match is
        // played, so the container is locked (opponent-visible) on creation.
        let lineup = sqlx::query_as::<_, MatchLineupRow>(
            r"
            INSERT INTO match_lineups (match_id, registration_id, status, locked_at, updated_at)
            VALUES ($1, $2, 'locked', NOW(), NOW())
            ON CONFLICT (match_id, registration_id) DO UPDATE
            SET updated_at = NOW()
            RETURNING *
            ",
        )
        .bind(cmd.match_id.as_uuid())
        .bind(cmd.registration_id.as_uuid())
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        let lineup_id = lineup.id;

        // Replace demo rows for this game_number (per-map, re-ingestion safe).
        sqlx::query(
            r"DELETE FROM match_lineup_players
              WHERE lineup_id = $1 AND source = 'demo'
                AND game_number IS NOT DISTINCT FROM $2",
        )
        .bind(lineup_id)
        .bind(cmd.game_number)
        .execute(&mut *tx)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        for p in &cmd.players {
            sqlx::query(
                r"
                INSERT INTO match_lineup_players
                    (lineup_id, player_id, source, game_number, is_substitute,
                     was_rostered, participation_status)
                VALUES ($1, $2, 'demo', $3, $4, $5, $6)
                ON CONFLICT (lineup_id, player_id, game_number, source) DO NOTHING
                ",
            )
            .bind(lineup_id)
            .bind(p.player_id.as_uuid())
            .bind(cmd.game_number)
            // Authoritative: a demo player not on the roster is a substitute.
            .bind(!p.was_rostered)
            .bind(p.was_rostered)
            .bind(p.participation_status.to_string())
            .execute(&mut *tx)
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;
        }

        tx.commit()
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(MatchLineup::from(lineup))
    }

    async fn replace_demo_game(&self, cmd: ReplaceDemoGameLineup) -> Result<bool, DomainError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;
        if !write_demo_game_in_tx(&mut tx, &cmd, true).await? {
            return Ok(false);
        }
        tx.commit()
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;
        Ok(true)
    }

    async fn clear_demo_game(
        &self,
        match_id: TournamentMatchId,
        game_number: Option<i32>,
    ) -> Result<u64, DomainError> {
        let internal = |e: sqlx::Error| DomainError::Internal(e.to_string());
        let mut tx = self.pool.begin().await.map_err(internal)?;
        lock_match_demo_lineups(&mut tx, match_id).await?;
        let result = sqlx::query(
            r"DELETE FROM match_lineup_players mlp
              USING match_lineups ml
              WHERE ml.id = mlp.lineup_id AND ml.match_id = $1
                AND mlp.source = 'demo'
                AND mlp.game_number IS NOT DISTINCT FROM $2",
        )
        .bind(match_id.as_uuid())
        .bind(game_number)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
        tx.commit().await.map_err(internal)?;
        Ok(result.rows_affected())
    }

    async fn prune_demo_games(&self, match_id: TournamentMatchId) -> Result<u64, DomainError> {
        let internal = |e: sqlx::Error| DomainError::Internal(e.to_string());
        let mut tx = self.pool.begin().await.map_err(internal)?;
        let pruned = prune_demo_games_in_tx(&mut tx, match_id).await?;
        tx.commit().await.map_err(internal)?;
        Ok(pruned)
    }

    async fn distinct_participants(
        &self,
        match_id: TournamentMatchId,
        registration_id: TournamentRegistrationId,
    ) -> Result<Vec<PlayerId>, DomainError> {
        // P-58 (residual): this read `source = 'demo'` alone, so a team that
        // played without a parsed demo credited NOBODY — a team registration's
        // `player_id` is None, so the caller's fallback had nothing to fall back
        // to, and the loss was reported only by a log line.
        //
        // Now: pick the single most authoritative source PRESENT, and return
        // only that source's players. The inner query chooses the source; the
        // outer returns its roster. Using one source rather than a union is the
        // point — a stale `declared` promise must not dilute an authoritative
        // `demo` record by adding players who did not actually play.
        //
        // `ELSE 5` catches any source added to the column later: it sorts last,
        // so a new source is used only when nothing better exists, rather than
        // silently outranking `demo` or being dropped on the floor.
        credited_lineup_players(&self.pool, match_id, registration_id).await
    }

    async fn is_lineup_required_for_match(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<bool, DomainError> {
        let required = sqlx::query_scalar::<_, bool>(
            r"
            SELECT COALESCE(ls.lineup_required, false)
            FROM tournament_matches tm
            JOIN tournaments t ON t.id = tm.tournament_id
            LEFT JOIN league_seasons ls ON ls.id = t.season_id
            WHERE tm.id = $1
            ",
        )
        .bind(match_id.as_uuid())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?
        .unwrap_or(false);
        Ok(required)
    }

    async fn list_players_by_source(
        &self,
        match_id: TournamentMatchId,
        source: LineupSource,
    ) -> Result<Vec<MatchLineupPlayer>, DomainError> {
        let rows = sqlx::query_as::<_, MatchLineupPlayerRow>(
            r"
            SELECT mlp.* FROM match_lineup_players mlp
            JOIN match_lineups ml ON ml.id = mlp.lineup_id
            WHERE ml.match_id = $1 AND mlp.source = $2
            ORDER BY mlp.game_number NULLS FIRST, mlp.created_at
            ",
        )
        .bind(match_id.as_uuid())
        .bind(source.to_string())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;
        Ok(rows.into_iter().map(MatchLineupPlayer::from).collect())
    }
}
