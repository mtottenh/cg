//! `PostgreSQL` implementation of `TournamentMatchRepository`.

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::DbPool;
use crate::entities::tournament::TournamentMatchRow;
use crate::transaction::DbTransaction;
use portal_core::types::TournamentMatchStatus;
use portal_core::{
    DomainError, GameId, LeagueId, PlayerId, TournamentBracketId, TournamentId, TournamentMatchId,
    TournamentRegistrationId, TournamentStageId, UserId,
};
use portal_domain::entities::tournament::TournamentMatch;
use portal_domain::repositories::CreateEntityChange;
use portal_domain::repositories::tournament::{
    CreateTournamentMatch, MatchLinkCandidate, ParticipantSlot, TournamentMatchRepository,
    UpdateTournamentMatch,
};

/// `PostgreSQL` implementation of `TournamentMatchRepository`.
#[derive(Debug, Clone)]
pub struct PgTournamentMatchRepository {
    pool: DbPool,
}

impl PgTournamentMatchRepository {
    /// Create a new repository instance.
    pub const fn new(pool: DbPool) -> Self {
        Self { pool }
    }
}

/// The textual statuses satisfying `pred`, for a `status = ANY($n)` guard
/// that must agree with a domain predicate.
fn statuses_where(pred: impl Fn(&TournamentMatchStatus) -> bool) -> Vec<String> {
    TournamentMatchStatus::ALL
        .iter()
        .filter(|s| pred(s))
        .map(ToString::to_string)
        .collect()
}

/// Supersede every pending result claim on a match that has just been
/// decided some other way (forfeit, double forfeit). Left pending, such a
/// claim was later auto-confirmed — or confirmed by the opponent — and
/// rewrote the forfeit with the claimed result.
async fn supersede_pending_claims_in_tx(
    tx: &mut DbTransaction<'_>,
    match_id: TournamentMatchId,
) -> Result<(), DomainError> {
    sqlx::query(
        r"
        UPDATE result_claims
        SET status = 'superseded', updated_at = NOW()
        WHERE match_id = $1 AND status = 'pending'
        ",
    )
    .bind(match_id.as_uuid())
    .execute(&mut **tx)
    .await
    .map_err(|e| DomainError::Internal(format!("Failed to supersede pending claims: {e}")))?;
    Ok(())
}

/// SQL predicate over a `tournament_matches` row aliased `m`: it is
/// `completed` and a result review attached to its latest result claim is
/// still pending. Shared with the stage adapter's settled-stage listing so
/// the two cannot disagree about what "under review" means.
pub(crate) const RESULT_UNDER_REVIEW_SQL: &str = r"
    (m.status = 'completed' AND EXISTS (
        SELECT 1 FROM result_reviews r
        WHERE r.match_id = m.id
          AND r.status::text IN ('pending_acknowledgment', 'pending_admin_review')
          AND r.result_claim_id = (
              SELECT c.id FROM result_claims c
              WHERE c.match_id = m.id
              ORDER BY c.created_at DESC, c.id DESC
              LIMIT 1
          )
    ))";

#[async_trait]
impl TournamentMatchRepository for PgTournamentMatchRepository {
    async fn find_by_id(
        &self,
        id: TournamentMatchId,
    ) -> Result<Option<TournamentMatch>, DomainError> {
        let row = sqlx::query_as::<_, TournamentMatchRow>(
            "SELECT * FROM tournament_matches WHERE id = $1",
        )
        .bind(id.as_uuid())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(row.map(TournamentMatch::from))
    }

    async fn find_by_position(
        &self,
        bracket_id: TournamentBracketId,
        position: &str,
    ) -> Result<Option<TournamentMatch>, DomainError> {
        let row = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            SELECT * FROM tournament_matches
            WHERE bracket_id = $1 AND bracket_position = $2
            ",
        )
        .bind(bracket_id.as_uuid())
        .bind(position)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(row.map(TournamentMatch::from))
    }

    async fn create(&self, cmd: CreateTournamentMatch) -> Result<TournamentMatch, DomainError> {
        let id = uuid::Uuid::now_v7();
        let now = Utc::now();

        let participant1_source_json = cmd
            .participant1_source
            .as_ref()
            .and_then(|s| serde_json::to_value(s).ok());
        let participant2_source_json = cmd
            .participant2_source
            .as_ref()
            .and_then(|s| serde_json::to_value(s).ok());

        let row = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            INSERT INTO tournament_matches (
                id, bracket_id, stage_id, tournament_id,
                round, match_number, bracket_position,
                participant1_registration_id, participant2_registration_id,
                participant1_name, participant1_logo_url, participant1_seed,
                participant2_name, participant2_logo_url, participant2_seed,
                participant1_source, participant2_source,
                match_format, maps_required,
                winner_progresses_to, loser_progresses_to,
                created_at, updated_at
            )
            VALUES (
                $1, $2, $3, $4, $5, $6, $7, $8, $9, $10,
                $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23
            )
            RETURNING *
            ",
        )
        .bind(id)
        .bind(cmd.bracket_id.as_uuid())
        .bind(cmd.stage_id.as_uuid())
        .bind(cmd.tournament_id.as_uuid())
        .bind(cmd.round)
        .bind(cmd.match_number)
        .bind(&cmd.bracket_position)
        .bind(cmd.participant1_registration_id.map(|id| id.as_uuid()))
        .bind(cmd.participant2_registration_id.map(|id| id.as_uuid()))
        .bind(&cmd.participant1_name)
        .bind(&cmd.participant1_logo_url)
        .bind(cmd.participant1_seed)
        .bind(&cmd.participant2_name)
        .bind(&cmd.participant2_logo_url)
        .bind(cmd.participant2_seed)
        .bind(participant1_source_json)
        .bind(participant2_source_json)
        .bind(cmd.match_format.to_string())
        .bind(cmd.maps_required)
        .bind(cmd.winner_progresses_to.map(|id| id.as_uuid()))
        .bind(cmd.loser_progresses_to.map(|id| id.as_uuid()))
        .bind(now)
        .bind(now)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(TournamentMatch::from(row))
    }

    async fn update(
        &self,
        id: TournamentMatchId,
        update: UpdateTournamentMatch,
    ) -> Result<TournamentMatch, DomainError> {
        let now = Utc::now();

        let row = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            UPDATE tournament_matches SET
                scheduled_at = COALESCE($2, scheduled_at),
                schedule_deadline = COALESCE($3, schedule_deadline),
                stream_url = COALESCE($4, stream_url),
                vod_url = COALESCE($5, vod_url),
                updated_at = $6
            WHERE id = $1
            RETURNING *
            ",
        )
        .bind(id.as_uuid())
        .bind(update.scheduled_at)
        .bind(update.schedule_deadline)
        .bind(&update.stream_url)
        .bind(&update.vod_url)
        .bind(now)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(TournamentMatch::from(row))
    }

    async fn update_status(
        &self,
        id: TournamentMatchId,
        status: TournamentMatchStatus,
    ) -> Result<TournamentMatch, DomainError> {
        let now = Utc::now();

        let row = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            UPDATE tournament_matches SET status = $2, updated_at = $3
            WHERE id = $1
            RETURNING *
            ",
        )
        .bind(id.as_uuid())
        .bind(status.to_string())
        .bind(now)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(TournamentMatch::from(row))
    }

    async fn set_veto_required(
        &self,
        id: TournamentMatchId,
        veto_required: bool,
    ) -> Result<TournamentMatch, DomainError> {
        let now = Utc::now();

        let row = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            UPDATE tournament_matches SET veto_required = $2, updated_at = $3
            WHERE id = $1
            RETURNING *
            ",
        )
        .bind(id.as_uuid())
        .bind(veto_required)
        .bind(now)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(TournamentMatch::from(row))
    }

    async fn list_scheduled_due(
        &self,
        before: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<TournamentMatch>, DomainError> {
        let rows = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            SELECT * FROM tournament_matches
            WHERE status = 'scheduled' AND scheduled_at IS NOT NULL AND scheduled_at <= $1
            ORDER BY scheduled_at
            LIMIT $2
            ",
        )
        .bind(before)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(rows.into_iter().map(TournamentMatch::from).collect())
    }

    async fn schedule_context(
        &self,
        match_id: TournamentMatchId,
        candidate: DateTime<Utc>,
    ) -> Result<portal_domain::services::tournament::schedule_clash::ScheduleContext, DomainError>
    {
        use portal_domain::services::tournament::schedule_clash::{
            ScheduleContext, ScheduleNeighbour, TEAM_CLASH_WINDOW_MINUTES,
        };

        let window = chrono::Duration::minutes(TEAM_CLASH_WINDOW_MINUTES);
        let rows = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            SELECT other.* FROM tournament_matches other
            JOIN tournament_matches this ON this.tournament_id = other.tournament_id
            WHERE this.id = $1
              AND other.id <> this.id
              AND other.scheduled_at IS NOT NULL
              AND other.scheduled_at > $2
              AND other.scheduled_at < $3
              AND other.status IN
                  ('scheduled', 'checking_in', 'pick_ban', 'in_progress', 'awaiting_result')
            ORDER BY other.scheduled_at
            ",
        )
        .bind(match_id.as_uuid())
        .bind(candidate - window)
        .bind(candidate + window)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        // One enabled server for the game, and the tournament plays on it.
        let single: Option<(bool,)> = sqlx::query_as(
            r"
            SELECT COALESCE(t.settings -> 'game_server' ->> 'enabled', 'false') = 'true'
                   AND (SELECT COUNT(*) FROM game_servers gs
                        WHERE gs.game_id = t.game_id AND gs.enabled) = 1
            FROM tournament_matches m
            JOIN tournaments t ON t.id = m.tournament_id
            WHERE m.id = $1
            ",
        )
        .bind(match_id.as_uuid())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(ScheduleContext {
            neighbours: rows
                .into_iter()
                .map(TournamentMatch::from)
                .filter_map(|m| {
                    Some(ScheduleNeighbour {
                        match_id: m.id,
                        participant1_registration_id: m.participant1_registration_id,
                        participant2_registration_id: m.participant2_registration_id,
                        participant1_name: m.participant1_name,
                        participant2_name: m.participant2_name,
                        scheduled_at: m.scheduled_at?,
                    })
                })
                .collect(),
            single_game_server: single.is_some_and(|(s,)| s),
        })
    }

    async fn list_checkin_expired(
        &self,
        now: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<TournamentMatch>, DomainError> {
        let rows = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            SELECT * FROM tournament_matches
            WHERE status = 'checking_in'
              AND check_in_deadline IS NOT NULL
              AND check_in_deadline < $1
            ORDER BY check_in_deadline
            LIMIT $2
            ",
        )
        .bind(now)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(rows.into_iter().map(TournamentMatch::from).collect())
    }

    async fn list_checkin_missing_deadline(
        &self,
        limit: i64,
    ) -> Result<Vec<TournamentMatch>, DomainError> {
        let rows = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            SELECT * FROM tournament_matches
            WHERE status = 'checking_in'
              AND check_in_deadline IS NULL
            ORDER BY updated_at
            LIMIT $1
            ",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(rows.into_iter().map(TournamentMatch::from).collect())
    }

    async fn list_checking_in_without_veto(
        &self,
        limit: i64,
    ) -> Result<Vec<TournamentMatch>, DomainError> {
        let rows = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            SELECT * FROM tournament_matches
            WHERE status = 'checking_in'
              AND veto_required = false
            ORDER BY updated_at
            LIMIT $1
            ",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(rows.into_iter().map(TournamentMatch::from).collect())
    }

    async fn set_check_in_deadline(
        &self,
        id: TournamentMatchId,
        deadline: DateTime<Utc>,
    ) -> Result<TournamentMatch, DomainError> {
        let now = Utc::now();

        let row = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            UPDATE tournament_matches SET check_in_deadline = $2, updated_at = $3
            WHERE id = $1
            RETURNING *
            ",
        )
        .bind(id.as_uuid())
        .bind(deadline)
        .bind(now)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(TournamentMatch::from(row))
    }

    async fn mark_pending_as_ready_bulk(
        &self,
        ids: &[TournamentMatchId],
    ) -> Result<u64, DomainError> {
        if ids.is_empty() {
            return Ok(0);
        }

        // Single `WHERE id = ANY($1) AND status = 'pending'` so the
        // full set either transitions or not. Prior code looped
        // `update_status` per id; a mid-loop failure left the bracket
        // half-Ready. Matches already beyond Pending (advanced, DQ'd,
        // forfeited) are silently skipped by the WHERE clause — we
        // don't want to accidentally un-progress them.
        let now = Utc::now();
        let uuids: Vec<uuid::Uuid> = ids
            .iter()
            .map(portal_core::TournamentMatchId::as_uuid)
            .collect();

        let result = sqlx::query(
            r"
            UPDATE tournament_matches
            SET status = 'ready', updated_at = $2
            WHERE id = ANY($1) AND status = 'pending'
            ",
        )
        .bind(&uuids)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(result.rows_affected())
    }

    async fn clear_participant(
        &self,
        id: TournamentMatchId,
        slot: ParticipantSlot,
    ) -> Result<TournamentMatch, DomainError> {
        // P-83: inverse of `assign_participant`. Clears the denormalised name,
        // logo and seed alongside the id — leaving those behind would show a
        // phantom opponent in a slot with no registration.
        let now = Utc::now();
        let sql = match slot {
            ParticipantSlot::One => {
                r"
                UPDATE tournament_matches SET
                    participant1_registration_id = NULL,
                    participant1_name = NULL,
                    participant1_logo_url = NULL,
                    participant1_seed = NULL,
                    updated_at = $2
                WHERE id = $1
                RETURNING *
                "
            }
            ParticipantSlot::Two => {
                r"
                UPDATE tournament_matches SET
                    participant2_registration_id = NULL,
                    participant2_name = NULL,
                    participant2_logo_url = NULL,
                    participant2_seed = NULL,
                    updated_at = $2
                WHERE id = $1
                RETURNING *
                "
            }
        };

        let row = sqlx::query_as::<_, TournamentMatchRow>(sql)
            .bind(id.as_uuid())
            .bind(now)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?
            .ok_or(DomainError::TournamentMatchNotFound(id))?;

        Ok(row.into())
    }

    async fn assign_participant(
        &self,
        id: TournamentMatchId,
        slot: ParticipantSlot,
        registration_id: TournamentRegistrationId,
        name: String,
        logo_url: Option<String>,
        seed: Option<i32>,
    ) -> Result<TournamentMatch, DomainError> {
        let now = Utc::now();

        let row = match slot {
            ParticipantSlot::One => {
                sqlx::query_as::<_, TournamentMatchRow>(
                    r"
                    UPDATE tournament_matches SET
                        participant1_registration_id = $2,
                        participant1_name = $3,
                        participant1_logo_url = $4,
                        participant1_seed = $5,
                        updated_at = $6
                    WHERE id = $1
                    RETURNING *
                    ",
                )
                .bind(id.as_uuid())
                .bind(registration_id.as_uuid())
                .bind(&name)
                .bind(&logo_url)
                .bind(seed)
                .bind(now)
                .fetch_one(&self.pool)
                .await
            }
            ParticipantSlot::Two => {
                sqlx::query_as::<_, TournamentMatchRow>(
                    r"
                    UPDATE tournament_matches SET
                        participant2_registration_id = $2,
                        participant2_name = $3,
                        participant2_logo_url = $4,
                        participant2_seed = $5,
                        updated_at = $6
                    WHERE id = $1
                    RETURNING *
                    ",
                )
                .bind(id.as_uuid())
                .bind(registration_id.as_uuid())
                .bind(&name)
                .bind(&logo_url)
                .bind(seed)
                .bind(now)
                .fetch_one(&self.pool)
                .await
            }
        }
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(TournamentMatch::from(row))
    }

    async fn submit_result(
        &self,
        id: TournamentMatchId,
        participant1_score: i32,
        participant2_score: i32,
        winner_id: TournamentRegistrationId,
        loser_id: TournamentRegistrationId,
    ) -> Result<TournamentMatch, DomainError> {
        let now = Utc::now();

        let row = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            UPDATE tournament_matches SET
                participant1_score = $2,
                participant2_score = $3,
                winner_registration_id = $4,
                loser_registration_id = $5,
                completed_at = $6,
                status = 'completed',
                updated_at = $6
            WHERE id = $1
            RETURNING *
            ",
        )
        .bind(id.as_uuid())
        .bind(participant1_score)
        .bind(participant2_score)
        .bind(winner_id.as_uuid())
        .bind(loser_id.as_uuid())
        .bind(now)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(TournamentMatch::from(row))
    }

    async fn override_result_audited(
        &self,
        id: TournamentMatchId,
        participant1_score: i32,
        participant2_score: i32,
        winner_id: TournamentRegistrationId,
        loser_id: TournamentRegistrationId,
        audit: CreateEntityChange,
    ) -> Result<TournamentMatch, DomainError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;

        // The score write is `submit_result_in_tx` — literally the same
        // statement the confirmed-claim and adjusted-dispute paths run, so an
        // overridden match row is indistinguishable from a normally-recorded
        // one and everything derived from it (standings, progression) keeps
        // working. Duplicating the UPDATE here is how those three paths would
        // drift apart.
        let match_ = Self::submit_result_in_tx(
            &mut tx,
            id,
            participant1_score,
            participant2_score,
            winner_id,
            loser_id,
        )
        .await?;

        // Same transaction as the score write. `ip_address` needs the explicit
        // `::inet` cast for the same reason it does in
        // `PgEntityChangeRepository::create` — the bound value is text.
        sqlx::query(
            r"
            INSERT INTO entity_changes (
                entity_type, entity_id, change_type, field_name,
                old_value, new_value, changed_by,
                request_id, ip_address, user_agent
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9::inet, $10)
            ",
        )
        .bind(&audit.entity_type)
        .bind(audit.entity_id)
        .bind(audit.change_type.to_string())
        .bind(&audit.field_name)
        .bind(&audit.old_value)
        .bind(&audit.new_value)
        .bind(audit.changed_by.as_uuid())
        .bind(&audit.request_id)
        .bind(&audit.ip_address)
        .bind(&audit.user_agent)
        .execute(&mut *tx)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        tx.commit()
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(match_)
    }

    async fn set_series_progress(
        &self,
        id: TournamentMatchId,
        participant1_maps: i32,
        participant2_maps: i32,
    ) -> Result<bool, DomainError> {
        let result = sqlx::query(
            r"
            UPDATE tournament_matches SET
                participant1_score = $2,
                participant2_score = $3,
                updated_at = NOW()
            WHERE id = $1
              AND winner_registration_id IS NULL
              AND status IN ('pick_ban', 'in_progress')
              AND (participant1_score IS DISTINCT FROM $2
                   OR participant2_score IS DISTINCT FROM $3)
            ",
        )
        .bind(id.as_uuid())
        .bind(participant1_maps)
        .bind(participant2_maps)
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;
        Ok(result.rows_affected() > 0)
    }

    async fn clear_result(&self, id: TournamentMatchId) -> Result<TournamentMatch, DomainError> {
        let now = Utc::now();

        // Standings are derived from decided rows carrying BOTH a winner and
        // a loser, so nulling those two columns is what takes this match out
        // of the calculation. Running it on an already-cleared match is a
        // no-op — which is exactly what makes revert idempotent.
        //
        // A *played* result's scores are deliberately kept: they are audit
        // data, and the admin reapply path (revert, then re-record the winner)
        // rewrites the winner over the same series score. A *forfeit's* score
        // is not a score anyone played — it is the synthetic walkover the
        // forfeit wrote — so it goes with the forfeit: a reverted forfeit used
        // to sit there open for play still showing 2–0.
        //
        // A decided match (`completed` / `forfeit`) also leaves that status
        // for `awaiting_result`. Left `completed`, a reverted match still
        // counted as finished for bracket completion while carrying no
        // result, captains could not re-report it (claims need
        // in_progress/awaiting_result) and the admin override refused it —
        // a dead match. Any other status is left alone.
        //
        // A reverted forfeit's record is superseded in the same transaction
        // (kept for audit, `superseded_at` stamped): the match is no longer
        // decided by it, so it must not read as this match's forfeit — the
        // reopened match can be forfeited again, for either side, or played.
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;

        sqlx::query(
            r"
            UPDATE forfeit_records SET superseded_at = $2
            WHERE match_id = $1
              AND superseded_at IS NULL
              AND EXISTS (
                  SELECT 1 FROM tournament_matches
                  WHERE id = $1 AND status = 'forfeit'
              )
            ",
        )
        .bind(id.as_uuid())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        // The match's completion sagas are retired the same way
        // (`compensated`: the result they carry was taken back):
        //
        // - a completed one *of a forfeit* (the saga's own input says so —
        //   not the match's current status: a played result's saga kept
        //   across a revert must stay kept when a forfeit recorded on top of
        //   it is reverted in turn), because settlement treats a
        //   completed `match_completion` saga as "progression already ran"
        //   and skips it, so the result recorded on the reopened match — a
        //   forfeit for the other side, a played result — would otherwise
        //   never be advanced: the right team would stay out of the next
        //   round. A forfeit's saga skipped the player-stats step, so
        //   running a full saga for the next result counts nothing twice.
        //   A *played* result's completed saga is kept: its stats are
        //   counted, and a full saga for whatever is recorded next (a
        //   ruling settles through `settle_result`) would count them again.
        //   Reverting a played result only reopens round-robin / Swiss
        //   matches, whose standings settlement re-derives either way;
        // - an unfinished one (failed, pending, running, paused), because
        //   each would complete the match with the *reverted* result: the
        //   lifecycle pass re-drives a failed saga, and the result re-recorded
        //   the old winner over the reopened match.
        sqlx::query(
            r"
            UPDATE saga_executions SET status = 'compensated', updated_at = $2
            WHERE match_id = $1
              AND saga_type = 'match_completion'
              AND (
                  status IN ('failed', 'pending', 'running', 'paused')
                  OR (status = 'completed' AND input_data->>'is_forfeit' = 'true')
              )
              AND EXISTS (
                  SELECT 1 FROM tournament_matches
                  WHERE id = $1 AND status IN ('completed', 'forfeit')
              )
            ",
        )
        .bind(id.as_uuid())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        let row = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            UPDATE tournament_matches SET
                winner_registration_id = NULL,
                loser_registration_id = NULL,
                participant1_score = CASE WHEN status = 'forfeit' THEN 0 ELSE participant1_score END,
                participant2_score = CASE WHEN status = 'forfeit' THEN 0 ELSE participant2_score END,
                completed_at = NULL,
                status = CASE WHEN status IN ('completed', 'forfeit')
                              THEN 'awaiting_result' ELSE status END,
                updated_at = $2
            WHERE id = $1
            RETURNING *
            ",
        )
        .bind(id.as_uuid())
        .bind(now)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        tx.commit()
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(TournamentMatch::from(row))
    }

    async fn schedule(
        &self,
        id: TournamentMatchId,
        scheduled_at: DateTime<Utc>,
    ) -> Result<TournamentMatch, DomainError> {
        let now = Utc::now();

        // Note: Only update scheduled_at. The status transition is handled
        // by the service layer through the transition() method.
        let row = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            UPDATE tournament_matches SET
                scheduled_at = $2,
                updated_at = $3
            WHERE id = $1
            RETURNING *
            ",
        )
        .bind(id.as_uuid())
        .bind(scheduled_at)
        .bind(now)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(TournamentMatch::from(row))
    }

    async fn start(&self, id: TournamentMatchId) -> Result<TournamentMatch, DomainError> {
        let now = Utc::now();

        let row = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            UPDATE tournament_matches SET
                started_at = $2,
                status = 'in_progress',
                updated_at = $2
            WHERE id = $1
            RETURNING *
            ",
        )
        .bind(id.as_uuid())
        .bind(now)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(TournamentMatch::from(row))
    }

    async fn check_in_participant(
        &self,
        id: TournamentMatchId,
        slot: ParticipantSlot,
        checked_in_by: UserId,
    ) -> Result<TournamentMatch, DomainError> {
        let now = Utc::now();

        let row = match slot {
            ParticipantSlot::One => {
                sqlx::query_as::<_, TournamentMatchRow>(
                    r"
                    UPDATE tournament_matches SET
                        participant1_checked_in_at = $2,
                        participant1_checked_in_by = $3,
                        updated_at = $2
                    WHERE id = $1
                    RETURNING *
                    ",
                )
                .bind(id.as_uuid())
                .bind(now)
                .bind(checked_in_by.as_uuid())
                .fetch_one(&self.pool)
                .await
            }
            ParticipantSlot::Two => {
                sqlx::query_as::<_, TournamentMatchRow>(
                    r"
                    UPDATE tournament_matches SET
                        participant2_checked_in_at = $2,
                        participant2_checked_in_by = $3,
                        updated_at = $2
                    WHERE id = $1
                    RETURNING *
                    ",
                )
                .bind(id.as_uuid())
                .bind(now)
                .bind(checked_in_by.as_uuid())
                .fetch_one(&self.pool)
                .await
            }
        }
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(TournamentMatch::from(row))
    }

    async fn complete(&self, id: TournamentMatchId) -> Result<TournamentMatch, DomainError> {
        let now = Utc::now();

        let row = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            UPDATE tournament_matches SET
                completed_at = $2,
                status = 'completed',
                updated_at = $2
            WHERE id = $1
            RETURNING *
            ",
        )
        .bind(id.as_uuid())
        .bind(now)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(TournamentMatch::from(row))
    }

    async fn forfeit(
        &self,
        id: TournamentMatchId,
        winner_id: TournamentRegistrationId,
        loser_id: TournamentRegistrationId,
        winner_score: i32,
        loser_score: i32,
    ) -> Result<TournamentMatch, DomainError> {
        let now = Utc::now();
        let forfeitable = statuses_where(TournamentMatchStatus::can_forfeit_administratively);

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;

        // The walkover score goes into the slot the winner occupies, so the
        // derived standings (which read the winner's games from that slot)
        // credit a walkover exactly the way they credit a played result.
        //
        // Status guard: the service checked the status on a row it read
        // earlier, so two concurrent forfeits (one per side, say) both passed
        // that check. Without the guard both writes landed — the row named
        // the second caller's winner while the first caller had already
        // advanced theirs. Now the loser of the race updates nothing.
        let row = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            UPDATE tournament_matches SET
                winner_registration_id = $2,
                loser_registration_id = $3,
                participant1_score = CASE WHEN participant1_registration_id = $2 THEN $5 ELSE $6 END,
                participant2_score = CASE WHEN participant1_registration_id = $2 THEN $6 ELSE $5 END,
                completed_at = $4,
                status = 'forfeit',
                updated_at = $4
            WHERE id = $1 AND status = ANY($7)
            RETURNING *
            ",
        )
        .bind(id.as_uuid())
        .bind(winner_id.as_uuid())
        .bind(loser_id.as_uuid())
        .bind(now)
        .bind(winner_score)
        .bind(loser_score)
        .bind(&forfeitable)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?
        .ok_or_else(|| {
            DomainError::Conflict(
                "Match can no longer be forfeited — it was decided by another request".to_string(),
            )
        })?;

        supersede_pending_claims_in_tx(&mut tx, id).await?;

        tx.commit()
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(TournamentMatch::from(row))
    }

    async fn any_result_under_review_in_bracket(
        &self,
        bracket_id: TournamentBracketId,
    ) -> Result<bool, DomainError> {
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM tournament_matches m \
             WHERE m.bracket_id = $1 AND {RESULT_UNDER_REVIEW_SQL})"
        );
        sqlx::query_scalar::<_, bool>(&sql)
            .bind(bracket_id.as_uuid())
            .fetch_one(&self.pool)
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))
    }

    async fn has_result_under_review(&self, id: TournamentMatchId) -> Result<bool, DomainError> {
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM tournament_matches m \
             WHERE m.id = $1 AND {RESULT_UNDER_REVIEW_SQL})"
        );
        sqlx::query_scalar::<_, bool>(&sql)
            .bind(id.as_uuid())
            .fetch_one(&self.pool)
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))
    }

    async fn cancel_without_result(
        &self,
        id: TournamentMatchId,
    ) -> Result<TournamentMatch, DomainError> {
        let open = statuses_where(|s| !s.is_terminal());

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;

        let row = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            UPDATE tournament_matches SET status = 'cancelled', updated_at = NOW()
            WHERE id = $1 AND status = ANY($2)
            RETURNING *
            ",
        )
        .bind(id.as_uuid())
        .bind(&open)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?
        .ok_or_else(|| {
            DomainError::Conflict(
                "Match can no longer be called off — it was decided by another request".to_string(),
            )
        })?;

        supersede_pending_claims_in_tx(&mut tx, id).await?;

        tx.commit()
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(TournamentMatch::from(row))
    }

    async fn file_dispute(
        &self,
        id: TournamentMatchId,
        reason: String,
    ) -> Result<TournamentMatch, DomainError> {
        let now = Utc::now();

        let row = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            UPDATE tournament_matches SET
                disputed = true,
                dispute_reason = $2,
                status = 'disputed',
                updated_at = $3
            WHERE id = $1
            RETURNING *
            ",
        )
        .bind(id.as_uuid())
        .bind(&reason)
        .bind(now)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(TournamentMatch::from(row))
    }

    async fn resolve_dispute(
        &self,
        id: TournamentMatchId,
        resolved_by: UserId,
        resolution: String,
    ) -> Result<TournamentMatch, DomainError> {
        let now = Utc::now();

        let row = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            UPDATE tournament_matches SET
                dispute_resolved_by = $2,
                dispute_resolution = $3,
                dispute_resolved_at = $4,
                updated_at = $4
            WHERE id = $1
            RETURNING *
            ",
        )
        .bind(id.as_uuid())
        .bind(resolved_by.as_uuid())
        .bind(&resolution)
        .bind(now)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(TournamentMatch::from(row))
    }

    async fn list_by_bracket(
        &self,
        bracket_id: TournamentBracketId,
    ) -> Result<Vec<TournamentMatch>, DomainError> {
        let rows = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            SELECT * FROM tournament_matches
            WHERE bracket_id = $1
            ORDER BY round ASC, match_number ASC
            ",
        )
        .bind(bracket_id.as_uuid())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(rows.into_iter().map(TournamentMatch::from).collect())
    }

    async fn list_by_stage(
        &self,
        stage_id: TournamentStageId,
    ) -> Result<Vec<TournamentMatch>, DomainError> {
        let rows = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            SELECT * FROM tournament_matches
            WHERE stage_id = $1
            ORDER BY round ASC, match_number ASC
            ",
        )
        .bind(stage_id.as_uuid())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(rows.into_iter().map(TournamentMatch::from).collect())
    }

    async fn list_by_tournament(
        &self,
        tournament_id: TournamentId,
    ) -> Result<Vec<TournamentMatch>, DomainError> {
        let rows = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            SELECT * FROM tournament_matches
            WHERE tournament_id = $1
            ORDER BY round ASC, match_number ASC
            ",
        )
        .bind(tournament_id.as_uuid())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(rows.into_iter().map(TournamentMatch::from).collect())
    }

    async fn list_by_round(
        &self,
        bracket_id: TournamentBracketId,
        round: i32,
    ) -> Result<Vec<TournamentMatch>, DomainError> {
        let rows = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            SELECT * FROM tournament_matches
            WHERE bracket_id = $1 AND round = $2
            ORDER BY match_number ASC
            ",
        )
        .bind(bracket_id.as_uuid())
        .bind(round)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(rows.into_iter().map(TournamentMatch::from).collect())
    }

    async fn list_by_status(
        &self,
        tournament_id: TournamentId,
        status: TournamentMatchStatus,
    ) -> Result<Vec<TournamentMatch>, DomainError> {
        let rows = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            SELECT * FROM tournament_matches
            WHERE tournament_id = $1 AND status = $2
            ORDER BY round ASC, match_number ASC
            ",
        )
        .bind(tournament_id.as_uuid())
        .bind(status.to_string())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(rows.into_iter().map(TournamentMatch::from).collect())
    }

    async fn list_by_participant(
        &self,
        registration_id: TournamentRegistrationId,
    ) -> Result<Vec<TournamentMatch>, DomainError> {
        let rows = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            SELECT * FROM tournament_matches
            WHERE participant1_registration_id = $1 OR participant2_registration_id = $1
            ORDER BY round ASC, match_number ASC
            ",
        )
        .bind(registration_id.as_uuid())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(rows.into_iter().map(TournamentMatch::from).collect())
    }

    async fn list_by_player(
        &self,
        player_id: PlayerId,
        status: Option<TournamentMatchStatus>,
        tournament_id: Option<TournamentId>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<TournamentMatch>, DomainError> {
        let status_str = status.map(|s| s.to_string());
        let tournament_uuid = tournament_id.map(|id| id.as_uuid());

        let rows = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            -- `DISTINCT` is load-bearing: the join matches on EITHER participant
            -- slot, so a match where the player reaches both slots (e.g. an
            -- individual registration facing a team whose roster they are on)
            -- would otherwise be returned twice.
            --
            -- Because of that `DISTINCT`, Postgres requires every ORDER BY
            -- expression to appear in the select list — ordering by a bare
            -- `CASE tm.status ... END` made this query fail unconditionally
            -- (P-29): for SELECT DISTINCT, ORDER BY expressions must appear in
            -- select list. The status ranking is therefore selected as a named
            -- output column and ordered by that name. It is a pure function of
            -- `tm.status`, so it cannot make two otherwise-identical rows
            -- distinct.
            SELECT DISTINCT tm.*,
              CASE tm.status::text
                WHEN 'in_progress' THEN 1
                WHEN 'pick_ban' THEN 2
                WHEN 'checking_in' THEN 3
                WHEN 'scheduled' THEN 4
                WHEN 'ready' THEN 5
                WHEN 'awaiting_result' THEN 6
                WHEN 'disputed' THEN 7
                WHEN 'pending' THEN 8
                WHEN 'completed' THEN 9
                WHEN 'forfeit' THEN 10
                WHEN 'cancelled' THEN 11
                ELSE 99
              END AS status_rank
            FROM tournament_matches tm
            JOIN tournament_registrations tr
              ON tm.participant1_registration_id = tr.id
              OR tm.participant2_registration_id = tr.id
            LEFT JOIN league_team_members ltm
              ON tr.team_season_id = ltm.team_season_id
              AND ltm.player_id = $1
            LEFT JOIN tournament_adhoc_team_members atm
              ON tr.adhoc_team_id = atm.adhoc_team_id
              AND atm.player_id = $1
            WHERE (tr.player_id = $1 OR ltm.player_id IS NOT NULL OR atm.player_id IS NOT NULL)
              AND ($2::text IS NULL OR tm.status::text = $2)
              AND ($3::uuid IS NULL OR tm.tournament_id = $3)
            ORDER BY
              status_rank,
              tm.scheduled_at ASC NULLS LAST,
              tm.created_at DESC
            LIMIT $4 OFFSET $5
            ",
        )
        .bind(player_id.as_uuid())
        .bind(status_str.as_deref())
        .bind(tournament_uuid)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(rows.into_iter().map(TournamentMatch::from).collect())
    }

    async fn list_upcoming(
        &self,
        tournament_id: TournamentId,
        limit: i64,
    ) -> Result<Vec<TournamentMatch>, DomainError> {
        let rows = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            SELECT * FROM tournament_matches
            WHERE tournament_id = $1
              AND scheduled_at > NOW()
              AND status IN ('ready', 'scheduled')
            ORDER BY scheduled_at ASC
            LIMIT $2
            ",
        )
        .bind(tournament_id.as_uuid())
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(rows.into_iter().map(TournamentMatch::from).collect())
    }

    async fn bulk_create(
        &self,
        matches: Vec<CreateTournamentMatch>,
    ) -> Result<Vec<TournamentMatch>, DomainError> {
        if matches.is_empty() {
            return Ok(Vec::new());
        }

        // Previously this looped `self.create(cmd).await?` outside any
        // transaction, so a mid-generation failure committed the earlier
        // INSERTs and left the bracket half-populated. 23 columns per row
        // (including JSON-encoded participant sources) makes a single
        // UNNEST statement awkward, so we instead run every INSERT inside
        // one transaction that commits or rolls back atomically.
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;

        let mut results = Vec::with_capacity(matches.len());
        let now = Utc::now();

        for cmd in matches {
            let id = uuid::Uuid::now_v7();
            let participant1_source_json = cmd
                .participant1_source
                .as_ref()
                .and_then(|s| serde_json::to_value(s).ok());
            let participant2_source_json = cmd
                .participant2_source
                .as_ref()
                .and_then(|s| serde_json::to_value(s).ok());

            let row = sqlx::query_as::<_, TournamentMatchRow>(
                r"
                INSERT INTO tournament_matches (
                    id, bracket_id, stage_id, tournament_id,
                    round, match_number, bracket_position,
                    participant1_registration_id, participant2_registration_id,
                    participant1_name, participant1_logo_url, participant1_seed,
                    participant2_name, participant2_logo_url, participant2_seed,
                    participant1_source, participant2_source,
                    match_format, maps_required,
                    winner_progresses_to, loser_progresses_to,
                    created_at, updated_at
                )
                VALUES (
                    $1, $2, $3, $4, $5, $6, $7, $8, $9, $10,
                    $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23
                )
                RETURNING *
                ",
            )
            .bind(id)
            .bind(cmd.bracket_id.as_uuid())
            .bind(cmd.stage_id.as_uuid())
            .bind(cmd.tournament_id.as_uuid())
            .bind(cmd.round)
            .bind(cmd.match_number)
            .bind(&cmd.bracket_position)
            .bind(cmd.participant1_registration_id.map(|id| id.as_uuid()))
            .bind(cmd.participant2_registration_id.map(|id| id.as_uuid()))
            .bind(&cmd.participant1_name)
            .bind(&cmd.participant1_logo_url)
            .bind(cmd.participant1_seed)
            .bind(&cmd.participant2_name)
            .bind(&cmd.participant2_logo_url)
            .bind(cmd.participant2_seed)
            .bind(participant1_source_json)
            .bind(participant2_source_json)
            .bind(cmd.match_format.to_string())
            .bind(cmd.maps_required)
            .bind(cmd.winner_progresses_to.map(|id| id.as_uuid()))
            .bind(cmd.loser_progresses_to.map(|id| id.as_uuid()))
            .bind(now)
            .bind(now)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;

            results.push(TournamentMatch::from(row));
        }

        tx.commit()
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(results)
    }

    async fn delete(&self, id: TournamentMatchId) -> Result<(), DomainError> {
        sqlx::query("DELETE FROM tournament_matches WHERE id = $1")
            .bind(id.as_uuid())
            .execute(&self.pool)
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(())
    }

    async fn delete_by_bracket(&self, bracket_id: TournamentBracketId) -> Result<(), DomainError> {
        sqlx::query("DELETE FROM tournament_matches WHERE bracket_id = $1")
            .bind(bracket_id.as_uuid())
            .execute(&self.pool)
            .await
            .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(())
    }

    async fn set_progression_links(
        &self,
        id: TournamentMatchId,
        winner_progresses_to: Option<TournamentMatchId>,
        loser_progresses_to: Option<TournamentMatchId>,
    ) -> Result<(), DomainError> {
        sqlx::query(
            r"
            UPDATE tournament_matches
            SET winner_progresses_to = $2,
                loser_progresses_to = $3
            WHERE id = $1
            ",
        )
        .bind(id.as_uuid())
        .bind(winner_progresses_to.map(|id| id.as_uuid()))
        .bind(loser_progresses_to.map(|id| id.as_uuid()))
        .execute(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(())
    }

    async fn list_auto_link_candidates(
        &self,
        game_id: GameId,
        match_date: DateTime<Utc>,
        window_hours: i64,
        limit: i64,
    ) -> Result<Vec<MatchLinkCandidate>, DomainError> {
        // One round trip: candidate matches within the time window, each with
        // the Steam IDs of its participants (individual registration player,
        // or active team-season members for team registrations).
        let rows = sqlx::query_as::<_, MatchLinkCandidateRow>(
            r"
            WITH candidates AS (
                SELECT m.id AS match_id,
                       m.tournament_id,
                       t.league_id,
                       m.participant1_registration_id AS reg1,
                       m.participant2_registration_id AS reg2
                FROM tournament_matches m
                JOIN tournaments t ON t.id = m.tournament_id
                WHERE t.game_id = $1
                  -- PUG demos are linked directly by the MatchZy upload path;
                  -- containers here only burned candidate slots (review m9)
                  AND t.kind = 'standard'
                  AND m.participant1_registration_id IS NOT NULL
                  AND m.participant2_registration_id IS NOT NULL
                  AND (
                      (m.scheduled_at IS NOT NULL
                       AND m.scheduled_at >= $2 - $3 * INTERVAL '1 hour'
                       AND m.scheduled_at <= $2 + $3 * INTERVAL '1 hour')
                      OR
                      (m.scheduled_at IS NULL
                       AND COALESCE(t.started_at, t.starts_at) IS NOT NULL
                       AND COALESCE(t.started_at, t.starts_at) - $3 * INTERVAL '1 hour' <= $2
                       AND COALESCE(t.completed_at, t.ends_at, NOW()) + $3 * INTERVAL '1 hour' >= $2)
                  )
                ORDER BY ABS(EXTRACT(EPOCH FROM
                    (COALESCE(m.scheduled_at, t.started_at, t.starts_at) - $2)))
                LIMIT $4
            )
            SELECT c.match_id,
                   c.tournament_id,
                   c.league_id,
                   COALESCE(
                       array_agg(DISTINCT p.steam_id_64::text)
                           FILTER (WHERE p.steam_id_64 IS NOT NULL),
                       '{}'
                   ) AS steam_ids
            FROM candidates c
            JOIN tournament_registrations r
              ON r.id IN (c.reg1, c.reg2)
            LEFT JOIN league_team_members ltm
              ON ltm.team_season_id = r.team_season_id AND ltm.status = 'active'
            LEFT JOIN players p
              ON p.id = COALESCE(r.player_id, ltm.player_id)
            GROUP BY c.match_id, c.tournament_id, c.league_id
            ",
        )
        .bind(game_id.as_uuid())
        .bind(match_date)
        .bind(window_hours)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(rows
            .into_iter()
            .map(|row| MatchLinkCandidate {
                match_id: TournamentMatchId::from_uuid(row.match_id),
                tournament_id: TournamentId::from_uuid(row.tournament_id),
                league_id: row.league_id.map(LeagueId::from_uuid),
                steam_ids: row.steam_ids,
            })
            .collect())
    }
}

/// Row shape for [`TournamentMatchRepository::list_auto_link_candidates`].
#[derive(Debug, sqlx::FromRow)]
struct MatchLinkCandidateRow {
    match_id: uuid::Uuid,
    tournament_id: uuid::Uuid,
    league_id: Option<uuid::Uuid>,
    steam_ids: Vec<String>,
}

// =============================================================================
// TRANSACTIONAL METHODS
// =============================================================================

impl PgTournamentMatchRepository {
    /// Find a match by ID within a transaction.
    pub async fn find_by_id_in_tx(
        tx: &mut DbTransaction<'_>,
        id: TournamentMatchId,
    ) -> Result<Option<TournamentMatch>, DomainError> {
        let row = sqlx::query_as::<_, TournamentMatchRow>(
            "SELECT * FROM tournament_matches WHERE id = $1",
        )
        .bind(id.as_uuid())
        .fetch_optional(&mut **tx)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(row.map(TournamentMatch::from))
    }

    /// Update match status within a transaction.
    pub async fn update_status_in_tx(
        tx: &mut DbTransaction<'_>,
        id: TournamentMatchId,
        status: TournamentMatchStatus,
    ) -> Result<TournamentMatch, DomainError> {
        let now = Utc::now();

        let row = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            UPDATE tournament_matches SET status = $2, updated_at = $3
            WHERE id = $1
            RETURNING *
            ",
        )
        .bind(id.as_uuid())
        .bind(status.to_string())
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(TournamentMatch::from(row))
    }

    /// Submit match result within a transaction.
    pub async fn submit_result_in_tx(
        tx: &mut DbTransaction<'_>,
        id: TournamentMatchId,
        participant1_score: i32,
        participant2_score: i32,
        winner_id: TournamentRegistrationId,
        loser_id: TournamentRegistrationId,
    ) -> Result<TournamentMatch, DomainError> {
        let now = Utc::now();

        let row = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            UPDATE tournament_matches SET
                participant1_score = $2,
                participant2_score = $3,
                winner_registration_id = $4,
                loser_registration_id = $5,
                completed_at = $6,
                status = 'completed',
                updated_at = $6
            WHERE id = $1
            RETURNING *
            ",
        )
        .bind(id.as_uuid())
        .bind(participant1_score)
        .bind(participant2_score)
        .bind(winner_id.as_uuid())
        .bind(loser_id.as_uuid())
        .bind(now)
        .fetch_one(&mut **tx)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(TournamentMatch::from(row))
    }

    /// Assign a participant to a match slot within a transaction.
    pub async fn assign_participant_in_tx(
        tx: &mut DbTransaction<'_>,
        id: TournamentMatchId,
        slot: ParticipantSlot,
        registration_id: TournamentRegistrationId,
        name: String,
        logo_url: Option<String>,
        seed: Option<i32>,
    ) -> Result<TournamentMatch, DomainError> {
        let now = Utc::now();

        let row = match slot {
            ParticipantSlot::One => {
                sqlx::query_as::<_, TournamentMatchRow>(
                    r"
                    UPDATE tournament_matches SET
                        participant1_registration_id = $2,
                        participant1_name = $3,
                        participant1_logo_url = $4,
                        participant1_seed = $5,
                        updated_at = $6
                    WHERE id = $1
                    RETURNING *
                    ",
                )
                .bind(id.as_uuid())
                .bind(registration_id.as_uuid())
                .bind(&name)
                .bind(&logo_url)
                .bind(seed)
                .bind(now)
                .fetch_one(&mut **tx)
                .await
            }
            ParticipantSlot::Two => {
                sqlx::query_as::<_, TournamentMatchRow>(
                    r"
                    UPDATE tournament_matches SET
                        participant2_registration_id = $2,
                        participant2_name = $3,
                        participant2_logo_url = $4,
                        participant2_seed = $5,
                        updated_at = $6
                    WHERE id = $1
                    RETURNING *
                    ",
                )
                .bind(id.as_uuid())
                .bind(registration_id.as_uuid())
                .bind(&name)
                .bind(&logo_url)
                .bind(seed)
                .bind(now)
                .fetch_one(&mut **tx)
                .await
            }
        }
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(TournamentMatch::from(row))
    }

    /// List matches by bracket within a transaction.
    pub async fn list_by_bracket_in_tx(
        tx: &mut DbTransaction<'_>,
        bracket_id: TournamentBracketId,
    ) -> Result<Vec<TournamentMatch>, DomainError> {
        let rows = sqlx::query_as::<_, TournamentMatchRow>(
            r"
            SELECT * FROM tournament_matches
            WHERE bracket_id = $1
            ORDER BY round ASC, match_number ASC
            ",
        )
        .bind(bracket_id.as_uuid())
        .fetch_all(&mut **tx)
        .await
        .map_err(|e| DomainError::Internal(e.to_string()))?;

        Ok(rows.into_iter().map(TournamentMatch::from).collect())
    }
}
