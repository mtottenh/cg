//! Loads the evidence that maps a demo's teams to a match's sides.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use portal_core::ids::ServerReservationId;
use portal_core::{DemoId, DomainError, PlayerId, TournamentMatchId, TournamentRegistrationId};
use portal_domain::entities::demo_sides::{
    DemoSideFacts, ReservationRosterFact, RosterSpan, SideParticipant, SidePlayer,
};
use portal_domain::repositories::demo_sides::DemoSideEvidenceRepository;
use uuid::Uuid;

use crate::DbPool;

/// `PostgreSQL` implementation of [`DemoSideEvidenceRepository`].
#[derive(Clone)]
pub struct PgDemoSideEvidenceRepository {
    pool: DbPool,
}

impl PgDemoSideEvidenceRepository {
    /// Create a new repository.
    #[must_use]
    pub const fn new(pool: DbPool) -> Self {
        Self { pool }
    }
}

#[derive(sqlx::FromRow)]
struct MatchSidesRow {
    participant1_registration_id: Option<Uuid>,
    participant2_registration_id: Option<Uuid>,
    participant1_player_id: Option<Uuid>,
    participant2_player_id: Option<Uuid>,
    started_at: Option<DateTime<Utc>>,
    scheduled_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct ReservationRow {
    id: Uuid,
    created_at: DateTime<Utc>,
    went_live_at: Option<DateTime<Utc>>,
    completed_at: Option<DateTime<Utc>>,
    uploaded_this_demo: bool,
    match_config: Option<serde_json::Value>,
}

#[derive(sqlx::FromRow)]
struct RosterSpanRow {
    registration_id: Uuid,
    player_id: Uuid,
    joined_at: DateTime<Utc>,
    left_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct SidePlayerRow {
    registration_id: Uuid,
    player_id: Uuid,
}

impl From<SidePlayerRow> for SidePlayer {
    fn from(row: SidePlayerRow) -> Self {
        Self {
            registration_id: TournamentRegistrationId::from(row.registration_id),
            player_id: PlayerId::from(row.player_id),
        }
    }
}

fn internal(e: sqlx::Error) -> DomainError {
    DomainError::Internal(e.to_string())
}

impl PgDemoSideEvidenceRepository {
    async fn side_players(
        &self,
        sql: &str,
        key: Uuid,
        registrations: &[Uuid],
    ) -> Result<Vec<SidePlayer>, DomainError> {
        let rows = sqlx::query_as::<_, SidePlayerRow>(sql)
            .bind(key)
            .bind(registrations)
            .fetch_all(&self.pool)
            .await
            .map_err(internal)?;
        Ok(rows.into_iter().map(SidePlayer::from).collect())
    }
}

#[async_trait]
impl DemoSideEvidenceRepository for PgDemoSideEvidenceRepository {
    async fn load_facts(
        &self,
        match_id: TournamentMatchId,
        demo_id: Option<DemoId>,
    ) -> Result<Option<DemoSideFacts>, DomainError> {
        let Some(m) = sqlx::query_as::<_, MatchSidesRow>(
            r"
            SELECT m.participant1_registration_id, m.participant2_registration_id,
                   r1.player_id AS participant1_player_id,
                   r2.player_id AS participant2_player_id,
                   m.started_at, m.scheduled_at
            FROM tournament_matches m
            LEFT JOIN tournament_registrations r1 ON r1.id = m.participant1_registration_id
            LEFT JOIN tournament_registrations r2 ON r2.id = m.participant2_registration_id
            WHERE m.id = $1
            ",
        )
        .bind(match_id.as_uuid())
        .fetch_optional(&self.pool)
        .await
        .map_err(internal)?
        else {
            return Ok(None);
        };
        let (Some(reg1), Some(reg2)) = (
            m.participant1_registration_id,
            m.participant2_registration_id,
        ) else {
            return Ok(None);
        };
        let registrations = [reg1, reg2];

        // `demo_upload_attempts.matchzy_id` ties a server upload to the
        // reservation that played it.
        let reservations = sqlx::query_as::<_, ReservationRow>(
            r"
            SELECT r.id, r.created_at, r.went_live_at, r.completed_at, r.match_config,
                   ($2::uuid IS NOT NULL AND EXISTS (
                       SELECT 1 FROM demo_upload_attempts a
                       WHERE a.demo_id = $2 AND a.matchzy_id = r.matchzy_id
                   )) AS uploaded_this_demo
            FROM server_reservations r
            WHERE r.match_id = $1
            ORDER BY r.created_at
            ",
        )
        .bind(match_id.as_uuid())
        .bind(demo_id.map(|d| d.as_uuid()))
        .fetch_all(&self.pool)
        .await
        .map_err(internal)?;

        // When each map went live (stamped from MatchZy's per-map
        // `going_live`): the time anchor for a demo without a date.
        let game_started_at: Vec<(i32, DateTime<Utc>)> = sqlx::query_as(
            "SELECT game_number, started_at FROM tournament_match_games \
             WHERE match_id = $1 AND started_at IS NOT NULL",
        )
        .bind(match_id.as_uuid())
        .fetch_all(&self.pool)
        .await
        .map_err(internal)?;

        // Every seat the sides' team seasons ever had; the domain judges
        // them as of the map.
        let roster_spans = sqlx::query_as::<_, RosterSpanRow>(
            r"
            SELECT tr.id AS registration_id, m.player_id, m.joined_at, m.left_at
            FROM tournament_registrations tr
            JOIN league_team_members m ON m.team_season_id = tr.team_season_id
            WHERE tr.id = ANY($1)
            ",
        )
        .bind(&registrations[..])
        .fetch_all(&self.pool)
        .await
        .map_err(internal)?;

        let adhoc_members: Vec<SidePlayer> = sqlx::query_as::<_, SidePlayerRow>(
            r"
            SELECT tr.id AS registration_id, am.player_id
            FROM tournament_registrations tr
            JOIN tournament_adhoc_team_members am ON am.adhoc_team_id = tr.adhoc_team_id
            WHERE tr.id = ANY($1)
            ",
        )
        .bind(&registrations[..])
        .fetch_all(&self.pool)
        .await
        .map_err(internal)?
        .into_iter()
        .map(SidePlayer::from)
        .collect();

        // The same statuses as the effective player lists
        // (`list_effective_by_match`): what the server was given.
        let substitutes_in = self
            .side_players(
                r"
                SELECT registration_id, player_in_id AS player_id
                FROM match_substitutions
                WHERE match_id = $1 AND registration_id = ANY($2)
                  AND status IN ('applied', 'applying')
                  AND player_in_id IS NOT NULL
                ORDER BY created_at, id
                ",
                match_id.as_uuid(),
                &registrations,
            )
            .await?;

        let declared = self
            .side_players(
                r"
                SELECT ml.registration_id, mlp.player_id
                FROM match_lineups ml
                JOIN match_lineup_players mlp ON mlp.lineup_id = ml.id
                WHERE ml.match_id = $1 AND ml.registration_id = ANY($2)
                  AND mlp.source = 'declared'
                ",
                match_id.as_uuid(),
                &registrations,
            )
            .await?;

        Ok(Some(DemoSideFacts {
            participant1: SideParticipant {
                registration_id: TournamentRegistrationId::from(reg1),
                player_id: m.participant1_player_id.map(PlayerId::from),
            },
            participant2: SideParticipant {
                registration_id: TournamentRegistrationId::from(reg2),
                player_id: m.participant2_player_id.map(PlayerId::from),
            },
            match_started_at: m.started_at,
            match_scheduled_at: m.scheduled_at,
            game_started_at,
            reservations: reservations
                .into_iter()
                .map(|r| ReservationRosterFact {
                    reservation_id: ServerReservationId::from(r.id),
                    created_at: r.created_at,
                    went_live_at: r.went_live_at,
                    completed_at: r.completed_at,
                    uploaded_this_demo: r.uploaded_this_demo,
                    match_config: r.match_config,
                })
                .collect(),
            roster_spans: roster_spans
                .into_iter()
                .map(|r| RosterSpan {
                    registration_id: TournamentRegistrationId::from(r.registration_id),
                    player_id: PlayerId::from(r.player_id),
                    joined_at: r.joined_at,
                    left_at: r.left_at,
                })
                .collect(),
            adhoc_members,
            substitutes_in,
            declared,
        }))
    }
}
