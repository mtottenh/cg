//! PostgreSQL implementation of the notification repository.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use portal_core::errors::DomainError;
use std::sync::Arc;

use portal_core::ids::{
    NotificationDeliveryId, NotificationId, TournamentId, TournamentMatchId,
    TournamentRegistrationId, UserId,
};
use portal_domain::entities::notification::{
    Audience, ChannelOutcome, CheckInReminderCandidate, DeliveryResult, DeliveryStatus,
    DeliveryTargetKind, MatchNotificationContext, NewDelivery, NewNotification, Notification,
    NotificationDelivery, OutboxStats, TournamentNotificationSettings,
};
use portal_domain::repositories::NotificationRepository;
use uuid::Uuid;

use crate::DbPool;
use crate::entities::notification::{
    CheckInReminderRow, MatchNotificationContextRow, NotificationDeliveryRow, NotificationRow,
    TournamentNotificationSettingsRow,
};
use crate::secret_box::SecretBox;

/// PostgreSQL notification repository.
///
/// With a [`SecretBox`] webhook URLs are stored encrypted
/// (`discord_webhook_url_enc`); without one, in plaintext.
#[derive(Clone)]
pub struct PgNotificationRepository {
    pool: DbPool,
    secrets: Option<Arc<SecretBox>>,
}

/// The associated data a tournament's webhook URL is sealed with.
fn webhook_context(tournament_id: Uuid) -> String {
    format!("tournament_notification_settings.discord_webhook_url:{tournament_id}")
}

/// Keep stored error text short; the column is `VARCHAR(256)`.
fn clip(text: &str) -> String {
    text.chars().take(256).collect()
}

impl PgNotificationRepository {
    /// Create the repository; webhook URLs are stored in plaintext.
    #[must_use]
    pub const fn new(pool: DbPool) -> Self {
        Self {
            pool,
            secrets: None,
        }
    }

    /// Encrypt webhook URLs with `secrets` (when given).
    #[must_use]
    pub fn with_secrets(mut self, secrets: Option<Arc<SecretBox>>) -> Self {
        self.secrets = secrets;
        self
    }

    /// Whether webhook URLs are encrypted at rest.
    #[must_use]
    pub const fn encrypts(&self) -> bool {
        self.secrets.is_some()
    }

    /// Encrypt every webhook URL still stored in plaintext and clear the
    /// plaintext. Does nothing without a key. Returns how many were
    /// encrypted.
    ///
    /// # Errors
    ///
    /// A database error.
    pub async fn encrypt_stored_webhooks(&self) -> Result<u64, DomainError> {
        let Some(secrets) = &self.secrets else {
            return Ok(0);
        };
        let rows = sqlx::query_as::<_, (Uuid, String)>(
            r"
            SELECT tournament_id, discord_webhook_url FROM tournament_notification_settings
            WHERE discord_webhook_url IS NOT NULL
            ",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| db(&e))?;
        let mut done = 0;
        for (tournament_id, url) in rows {
            let sealed = secrets.seal(&url, &webhook_context(tournament_id));
            // Only if the URL did not change meanwhile.
            done += sqlx::query(
                r"
                UPDATE tournament_notification_settings
                SET discord_webhook_url_enc = $2, discord_webhook_url = NULL
                WHERE tournament_id = $1 AND discord_webhook_url = $3
                ",
            )
            .bind(tournament_id)
            .bind(sealed)
            .bind(&url)
            .execute(&self.pool)
            .await
            .map_err(|e| db(&e))?
            .rows_affected();
        }
        Ok(done)
    }

    fn settings_from_row(
        &self,
        r: TournamentNotificationSettingsRow,
    ) -> TournamentNotificationSettings {
        let (url, unreadable) = match (&r.discord_webhook_url_enc, &self.secrets) {
            (Some(sealed), Some(secrets)) => {
                match secrets.open(sealed, &webhook_context(r.tournament_id)) {
                    Some(url) => (Some(url), false),
                    None => (None, true),
                }
            }
            (Some(_), None) => (None, true),
            (None, _) => (r.discord_webhook_url, false),
        };
        TournamentNotificationSettings {
            tournament_id: TournamentId::from_uuid(r.tournament_id),
            discord_webhook_url: url,
            webhook_unreadable: unreadable,
            discord_enabled: r.discord_enabled,
            updated_at: r.updated_at,
            updated_by: r.updated_by.map(UserId::from_uuid),
            webhook_broken_at: r.webhook_broken_at,
            webhook_broken_reason: r.webhook_broken_reason,
            last_delivered_at: r.last_delivered_at,
            last_failed_at: r.last_failed_at,
            last_error: r.last_error,
            webhook_revision: r.webhook_revision,
            consecutive_rate_limits: r.consecutive_rate_limits,
        }
    }
}

impl From<NotificationDeliveryRow> for NotificationDelivery {
    fn from(r: NotificationDeliveryRow) -> Self {
        Self {
            id: NotificationDeliveryId::from_uuid(r.id),
            target_kind: r.target_kind,
            target_id: r.target_id,
            kind: r.kind,
            payload: r.payload,
            dedupe_key: r.dedupe_key,
            // The column's CHECK allows only known values.
            status: r.status.parse().unwrap_or(DeliveryStatus::Failed),
            attempts: r.attempts,
            next_attempt_at: r.next_attempt_at,
            expires_at: r.expires_at,
            claimed_at: r.claimed_at,
            claim_token: r.claim_token,
            sent_at: r.sent_at,
            last_error: r.last_error,
            discord_message_id: r.discord_message_id,
            created_at: r.created_at,
        }
    }
}

fn db(e: &sqlx::Error) -> DomainError {
    DomainError::Internal(e.to_string())
}

impl From<NotificationRow> for Notification {
    fn from(r: NotificationRow) -> Self {
        Self {
            id: NotificationId::from_uuid(r.id),
            user_id: UserId::from_uuid(r.user_id),
            kind: r.kind,
            title: r.title,
            body: r.body,
            link: r.link,
            tournament_id: r.tournament_id.map(TournamentId::from_uuid),
            match_id: r.match_id.map(TournamentMatchId::from_uuid),
            created_at: r.created_at,
            read_at: r.read_at,
        }
    }
}

#[async_trait]
impl NotificationRepository for PgNotificationRepository {
    async fn match_context(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Option<MatchNotificationContext>, DomainError> {
        let row = sqlx::query_as::<_, MatchNotificationContextRow>(
            r"
            SELECT tm.id AS match_id, tm.tournament_id, t.name AS tournament_name,
                   t.slug AS tournament_slug, tm.round,
                   tm.participant1_registration_id, tm.participant1_name,
                   tm.participant2_registration_id, tm.participant2_name,
                   tm.participant1_score, tm.participant2_score, tm.winner_registration_id,
                   tm.status,
                   -- The reservation that ended the series, so the confirmed
                   -- result shares MatchFinished's dedupe key. Prefer one that
                   -- reported series_end; never a cancelled/failed replacement.
                   (SELECT sr.id FROM server_reservations sr WHERE sr.match_id = tm.id
                      AND sr.status NOT IN ('cancelled', 'failed')
                    ORDER BY EXISTS (SELECT 1 FROM server_events se
                                     WHERE se.reservation_id = sr.id
                                       AND se.event_type = 'series_end') DESC,
                             sr.created_at DESC, sr.id DESC
                    LIMIT 1) AS latest_reservation_id
            FROM tournament_matches tm
            JOIN tournaments t ON t.id = tm.tournament_id
            WHERE tm.id = $1
            ",
        )
        .bind(match_id.as_uuid())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| db(&e))?;
        Ok(row.map(|r| MatchNotificationContext {
            match_id: TournamentMatchId::from_uuid(r.match_id),
            tournament_id: TournamentId::from_uuid(r.tournament_id),
            tournament_name: r.tournament_name,
            tournament_slug: r.tournament_slug,
            round: r.round,
            participant1_registration_id: r
                .participant1_registration_id
                .map(TournamentRegistrationId::from_uuid),
            participant1_name: r.participant1_name,
            participant2_registration_id: r
                .participant2_registration_id
                .map(TournamentRegistrationId::from_uuid),
            participant2_name: r.participant2_name,
            participant1_score: r.participant1_score,
            participant2_score: r.participant2_score,
            winner_registration_id: r
                .winner_registration_id
                .map(TournamentRegistrationId::from_uuid),
            status: r.status,
            latest_reservation_id: r.latest_reservation_id,
        }))
    }

    async fn recipients(
        &self,
        registration_ids: &[TournamentRegistrationId],
        audience: Audience,
    ) -> Result<Vec<UserId>, DomainError> {
        if registration_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<Uuid> = registration_ids
            .iter()
            .map(TournamentRegistrationId::as_uuid)
            .collect();
        let schedulers = audience == Audience::Schedulers;
        // Schedulers are the people who may act for the registration (the
        // same rule as match check-in and scheduling): the registered player,
        // or the team's captain, owner and active delegates. The roster is
        // the registered player, or every active member of the team.
        let users = sqlx::query_scalar::<_, Uuid>(
            r"
            WITH regs AS (
                SELECT tr.id, tr.tournament_id, tr.player_id, tr.team_season_id
                FROM tournament_registrations tr
                WHERE tr.id = ANY($1)
            ),
            people AS (
                SELECT r.player_id AS player_id FROM regs r WHERE r.player_id IS NOT NULL
                UNION
                SELECT ltm.player_id
                FROM regs r
                JOIN league_team_members ltm
                  ON ltm.team_season_id = r.team_season_id AND ltm.left_at IS NULL
                WHERE NOT $2 OR ltm.role = 'captain'
                UNION
                SELECT lt.owner_player_id
                FROM regs r
                JOIN league_team_seasons lts ON lts.id = r.team_season_id
                JOIN league_teams lt ON lt.id = lts.team_id
                WHERE $2 AND lt.owner_player_id IS NOT NULL
                UNION
                SELECT vd.player_id
                FROM regs r
                JOIN veto_delegates vd
                  ON vd.team_season_id = r.team_season_id
                 AND vd.revoked_at IS NULL
                 AND (vd.tournament_id IS NULL OR vd.tournament_id = r.tournament_id)
                WHERE $2
            )
            SELECT DISTINCT p.user_id
            FROM people pe
            JOIN players p ON p.id = pe.player_id
            ",
        )
        .bind(&ids)
        .bind(schedulers)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| db(&e))?;
        Ok(users.into_iter().map(UserId::from_uuid).collect())
    }

    async fn insert_for_users(
        &self,
        user_ids: &[UserId],
        n: &NewNotification,
    ) -> Result<Vec<UserId>, DomainError> {
        if user_ids.is_empty() {
            return Ok(Vec::new());
        }
        let users: Vec<Uuid> = user_ids.iter().map(UserId::as_uuid).collect();
        let ids: Vec<Uuid> = users.iter().map(|_| Uuid::now_v7()).collect();
        let written = sqlx::query_scalar::<_, Uuid>(
            r"
            INSERT INTO notifications
                (id, user_id, kind, title, body, link, tournament_id, match_id, dedupe_key)
            SELECT x.id, x.user_id, $3, $4, $5, $6, $7, $8, $9
            FROM UNNEST($1::uuid[], $2::uuid[]) AS x(id, user_id)
            ON CONFLICT (user_id, dedupe_key) WHERE dedupe_key IS NOT NULL DO NOTHING
            RETURNING user_id
            ",
        )
        .bind(&ids)
        .bind(&users)
        .bind(n.kind.as_str())
        .bind(&n.title)
        .bind(&n.body)
        .bind(&n.link)
        .bind(n.tournament_id.map(|t| t.as_uuid()))
        .bind(n.match_id.map(|m| m.as_uuid()))
        .bind(&n.dedupe_key)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| db(&e))?;
        Ok(written.into_iter().map(UserId::from_uuid).collect())
    }

    async fn list_for_user(
        &self,
        user_id: UserId,
        unread_only: bool,
        limit: i64,
        before: Option<NotificationId>,
    ) -> Result<Vec<Notification>, DomainError> {
        // `before` is a cursor into the user's own list; an id that is not
        // theirs matches nothing, so the page is empty rather than another
        // user's rows.
        let rows = sqlx::query_as::<_, NotificationRow>(
            r"
            SELECT * FROM notifications n
            WHERE n.user_id = $1
              AND (NOT $2 OR n.read_at IS NULL)
              AND (
                  $4::uuid IS NULL
                  OR (n.created_at, n.id) < (
                      SELECT c.created_at, c.id FROM notifications c
                      WHERE c.id = $4 AND c.user_id = $1
                  )
              )
            ORDER BY n.created_at DESC, n.id DESC
            LIMIT $3
            ",
        )
        .bind(user_id.as_uuid())
        .bind(unread_only)
        .bind(limit)
        .bind(before.map(|b| b.as_uuid()))
        .fetch_all(&self.pool)
        .await
        .map_err(|e| db(&e))?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    async fn unread_count(
        &self,
        user_id: UserId,
    ) -> Result<(i64, Option<NotificationId>), DomainError> {
        let (count, latest): (i64, Option<Uuid>) = sqlx::query_as(
            r"
            SELECT
                (SELECT COUNT(*) FROM notifications WHERE user_id = $1 AND read_at IS NULL),
                (SELECT id FROM notifications WHERE user_id = $1 AND read_at IS NULL
                 ORDER BY created_at DESC, id DESC LIMIT 1)
            ",
        )
        .bind(user_id.as_uuid())
        .fetch_one(&self.pool)
        .await
        .map_err(|e| db(&e))?;
        Ok((count, latest.map(NotificationId::from_uuid)))
    }

    async fn mark_read(
        &self,
        user_id: UserId,
        ids: Option<&[NotificationId]>,
        now: DateTime<Utc>,
    ) -> Result<u64, DomainError> {
        let ids: Option<Vec<Uuid>> =
            ids.map(|ids| ids.iter().map(NotificationId::as_uuid).collect());
        let done = sqlx::query(
            r"
            UPDATE notifications SET read_at = $3
            WHERE user_id = $1 AND read_at IS NULL
              AND ($2::uuid[] IS NULL OR id = ANY($2))
            ",
        )
        .bind(user_id.as_uuid())
        .bind(ids)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| db(&e))?;
        Ok(done.rows_affected())
    }

    async fn delete_expired(
        &self,
        read_before: DateTime<Utc>,
        any_before: DateTime<Utc>,
    ) -> Result<u64, DomainError> {
        let done = sqlx::query(
            r"
            DELETE FROM notifications
            WHERE (read_at IS NOT NULL AND created_at < $1) OR created_at < $2
            ",
        )
        .bind(read_before)
        .bind(any_before)
        .execute(&self.pool)
        .await
        .map_err(|e| db(&e))?;
        sqlx::query(
            r"
            DELETE FROM notification_deliveries
            WHERE created_at < $1 AND status NOT IN ('pending', 'sending')
            ",
        )
        .bind(read_before)
        .execute(&self.pool)
        .await
        .map_err(|e| db(&e))?;
        Ok(done.rows_affected())
    }

    async fn check_in_reminder_candidates(
        &self,
        now: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<Vec<CheckInReminderCandidate>, DomainError> {
        let rows = sqlx::query_as::<_, CheckInReminderRow>(
            r"
            SELECT tm.id AS match_id, side.registration_id, tm.check_in_deadline AS deadline
            FROM tournament_matches tm
            CROSS JOIN LATERAL (VALUES
                (tm.participant1_registration_id, tm.participant1_checked_in_at),
                (tm.participant2_registration_id, tm.participant2_checked_in_at)
            ) AS side(registration_id, checked_in_at)
            WHERE tm.status = 'checking_in'
              AND tm.check_in_deadline > $1
              AND tm.check_in_deadline <= $2
              AND side.registration_id IS NOT NULL
              AND side.checked_in_at IS NULL
            ",
        )
        .bind(now)
        .bind(until)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| db(&e))?;
        Ok(rows
            .into_iter()
            .map(|r| CheckInReminderCandidate {
                match_id: TournamentMatchId::from_uuid(r.match_id),
                registration_id: TournamentRegistrationId::from_uuid(r.registration_id),
                deadline: r.deadline,
            })
            .collect())
    }

    async fn get_settings(
        &self,
        tournament_id: TournamentId,
    ) -> Result<Option<TournamentNotificationSettings>, DomainError> {
        let row = sqlx::query_as::<_, TournamentNotificationSettingsRow>(
            "SELECT * FROM tournament_notification_settings WHERE tournament_id = $1",
        )
        .bind(tournament_id.as_uuid())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| db(&e))?;
        Ok(row.map(|r| self.settings_from_row(r)))
    }

    async fn upsert_settings(
        &self,
        tournament_id: TournamentId,
        discord_enabled: bool,
        webhook: Option<Option<String>>,
        updated_by: UserId,
    ) -> Result<TournamentNotificationSettings, DomainError> {
        let set_url = webhook.is_some();
        let url = webhook.flatten();
        let (plain, sealed) = match (&url, &self.secrets) {
            (Some(url), Some(secrets)) => (
                None,
                Some(secrets.seal(url, &webhook_context(tournament_id.as_uuid()))),
            ),
            (url, _) => (url.clone(), None),
        };
        // A new URL (or none) clears the broken mark: it is the fix.
        let row = sqlx::query_as::<_, TournamentNotificationSettingsRow>(
            r"
            INSERT INTO tournament_notification_settings
                (tournament_id, discord_webhook_url, discord_webhook_url_enc, discord_enabled,
                 updated_at, updated_by)
            VALUES ($1, $2, $6, $3, NOW(), $4)
            ON CONFLICT (tournament_id) DO UPDATE SET
                discord_enabled = EXCLUDED.discord_enabled,
                discord_webhook_url = CASE WHEN $5
                    THEN EXCLUDED.discord_webhook_url
                    ELSE tournament_notification_settings.discord_webhook_url END,
                discord_webhook_url_enc = CASE WHEN $5
                    THEN EXCLUDED.discord_webhook_url_enc
                    ELSE tournament_notification_settings.discord_webhook_url_enc END,
                webhook_broken_at = CASE WHEN $5
                    THEN NULL ELSE tournament_notification_settings.webhook_broken_at END,
                webhook_broken_reason = CASE WHEN $5
                    THEN NULL ELSE tournament_notification_settings.webhook_broken_reason END,
                webhook_revision = tournament_notification_settings.webhook_revision
                    + CASE WHEN $5 THEN 1 ELSE 0 END,
                consecutive_rate_limits = CASE WHEN $5
                    THEN 0 ELSE tournament_notification_settings.consecutive_rate_limits END,
                updated_at = NOW(),
                updated_by = EXCLUDED.updated_by
            RETURNING *
            ",
        )
        .bind(tournament_id.as_uuid())
        .bind(plain)
        .bind(discord_enabled)
        .bind(updated_by.as_uuid())
        .bind(set_url)
        .bind(sealed)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| db(&e))?;
        Ok(self.settings_from_row(row))
    }

    async fn enqueue_delivery(&self, d: &NewDelivery) -> Result<bool, DomainError> {
        let done = sqlx::query(
            r"
            INSERT INTO notification_deliveries
                (id, target_kind, target_id, kind, payload, dedupe_key, expires_at,
                 next_attempt_at, created_at)
            VALUES ($1, $2, $3, $4, $5, $6, $7, NOW(), clock_timestamp())
            ON CONFLICT (target_kind, target_id, dedupe_key) DO NOTHING
            ",
        )
        .bind(Uuid::now_v7())
        .bind(d.target_kind.as_str())
        .bind(d.target_id)
        .bind(d.kind.as_str())
        .bind(&d.payload)
        .bind(&d.dedupe_key)
        .bind(d.expires_at)
        .execute(&self.pool)
        .await
        .map_err(|e| db(&e))?;
        Ok(done.rows_affected() == 1)
    }

    async fn expire_deliveries(&self, now: DateTime<Utc>) -> Result<Vec<String>, DomainError> {
        sqlx::query_scalar::<_, String>(
            r"
            UPDATE notification_deliveries
            SET status = 'expired', claimed_at = NULL,
                last_error = COALESCE(last_error, 'not sent before it expired')
            WHERE status = 'pending' AND expires_at <= $1
            RETURNING kind
            ",
        )
        .bind(now)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| db(&e))
    }

    async fn release_stale_deliveries(
        &self,
        stale_after: chrono::Duration,
    ) -> Result<u64, DomainError> {
        #[allow(clippy::cast_precision_loss)]
        let secs = stale_after.num_milliseconds() as f64 / 1000.0;
        let done = sqlx::query(
            r"
            UPDATE notification_deliveries
            SET status = 'pending', claimed_at = NULL, claim_token = NULL
            WHERE status = 'sending'
              AND claimed_at < clock_timestamp() - make_interval(secs => $1)
            ",
        )
        .bind(secs)
        .execute(&self.pool)
        .await
        .map_err(|e| db(&e))?;
        Ok(done.rows_affected())
    }

    async fn claim_deliveries(
        &self,
        now: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<NotificationDelivery>, DomainError> {
        // Heads: each target's oldest pending row. A head that is not due
        // yet (backing off) holds the rest of its target back, which is what
        // keeps "map 1 live" ahead of "map 1 result". A second worker racing
        // for the same head re-checks `status = 'pending'` on the locked row
        // and skips it.
        let rows = sqlx::query_as::<_, NotificationDeliveryRow>(
            r"
            WITH heads AS (
                SELECT DISTINCT ON (d.target_kind, d.target_id)
                       d.id, d.target_kind, d.target_id, d.next_attempt_at
                FROM notification_deliveries d
                WHERE d.status = 'pending'
                ORDER BY d.target_kind, d.target_id, d.created_at, d.id
            ),
            ready AS (
                SELECT h.id FROM heads h
                WHERE h.next_attempt_at <= $1
                  AND NOT EXISTS (
                      SELECT 1 FROM notification_deliveries s
                      WHERE s.target_kind = h.target_kind AND s.target_id = h.target_id
                        AND s.status = 'sending')
                  AND NOT EXISTS (
                      SELECT 1 FROM tournament_notification_settings t
                      WHERE h.target_kind = 'tournament_channel'
                        AND t.tournament_id = h.target_id
                        AND t.webhook_broken_at IS NOT NULL)
                ORDER BY h.next_attempt_at
                LIMIT $2
            )
            UPDATE notification_deliveries d
            SET status = 'sending', claimed_at = clock_timestamp(), claim_token = gen_random_uuid()
            FROM ready
            WHERE d.id = ready.id AND d.status = 'pending'
            RETURNING d.*
            ",
        )
        .bind(now)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| db(&e))?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    async fn finish_delivery(
        &self,
        id: NotificationDeliveryId,
        claim_token: Uuid,
        result: &DeliveryResult,
    ) -> Result<bool, DomainError> {
        // Every update is fenced on the lease: a worker whose claim went
        // stale and was taken over must not overwrite the newer state.
        let query = match result {
            DeliveryResult::Sent {
                at,
                discord_message_id,
            } => sqlx::query(
                r"
                UPDATE notification_deliveries
                SET status = 'sent', sent_at = $3, discord_message_id = $4, claimed_at = NULL,
                    claim_token = NULL, last_error = NULL
                WHERE id = $1 AND status = 'sending' AND claim_token = $2
                ",
            )
            .bind(id.as_uuid())
            .bind(claim_token)
            .bind(*at)
            .bind(*discord_message_id),
            DeliveryResult::Retry {
                next_attempt_at,
                error,
                counts_as_attempt,
            } => sqlx::query(
                r"
                UPDATE notification_deliveries
                SET status = 'pending', next_attempt_at = $3, last_error = $4,
                    attempts = attempts + CASE WHEN $5 THEN 1 ELSE 0 END,
                    claimed_at = NULL, claim_token = NULL
                WHERE id = $1 AND status = 'sending' AND claim_token = $2
                ",
            )
            .bind(id.as_uuid())
            .bind(claim_token)
            .bind(*next_attempt_at)
            .bind(clip(error))
            .bind(*counts_as_attempt),
            DeliveryResult::Finished { status, error } => sqlx::query(
                r"
                UPDATE notification_deliveries
                SET status = $3, last_error = $4, claimed_at = NULL, claim_token = NULL,
                    attempts = attempts + CASE WHEN $3 = 'failed' THEN 1 ELSE 0 END
                WHERE id = $1 AND status = 'sending' AND claim_token = $2
                ",
            )
            .bind(id.as_uuid())
            .bind(claim_token)
            .bind(status.as_str())
            .bind(clip(error)),
        };
        let done = query.execute(&self.pool).await.map_err(|e| db(&e))?;
        Ok(done.rows_affected() == 1)
    }

    async fn mark_webhook_broken(
        &self,
        tournament_id: TournamentId,
        revision: i32,
        reason: &str,
        at: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        sqlx::query(
            r"
            UPDATE tournament_notification_settings
            SET webhook_broken_at = COALESCE(webhook_broken_at, $2), webhook_broken_reason = $3
            WHERE tournament_id = $1 AND webhook_revision = $4
            ",
        )
        .bind(tournament_id.as_uuid())
        .bind(at)
        .bind(clip(reason))
        .bind(revision)
        .execute(&self.pool)
        .await
        .map_err(|e| db(&e))?;
        Ok(())
    }

    async fn record_channel_outcome(
        &self,
        tournament_id: TournamentId,
        revision: i32,
        at: DateTime<Utc>,
        outcome: ChannelOutcome<'_>,
    ) -> Result<(), DomainError> {
        let query = match outcome {
            // A success proves the webhook works: clear a broken mark on the
            // same URL revision, and the 429 streak. Failures (below) only
            // count against the revision that failed: a late answer from a
            // replaced URL says nothing about the new one.
            ChannelOutcome::Delivered => sqlx::query(
                r"
                UPDATE tournament_notification_settings
                SET last_delivered_at = GREATEST(last_delivered_at, $2),
                    consecutive_rate_limits = 0,
                    webhook_broken_at = CASE WHEN webhook_revision = $3
                        THEN NULL ELSE webhook_broken_at END,
                    webhook_broken_reason = CASE WHEN webhook_revision = $3
                        THEN NULL ELSE webhook_broken_reason END
                WHERE tournament_id = $1
                ",
            )
            .bind(tournament_id.as_uuid())
            .bind(at)
            .bind(revision),
            ChannelOutcome::RateLimited(error) => sqlx::query(
                r"
                UPDATE tournament_notification_settings
                SET last_failed_at = GREATEST(last_failed_at, $2), last_error = $3,
                    consecutive_rate_limits = consecutive_rate_limits + 1
                WHERE tournament_id = $1 AND webhook_revision = $4
                ",
            )
            .bind(tournament_id.as_uuid())
            .bind(at)
            .bind(clip(error))
            .bind(revision),
            ChannelOutcome::Failed(error) => sqlx::query(
                r"
                UPDATE tournament_notification_settings
                SET last_failed_at = GREATEST(last_failed_at, $2), last_error = $3,
                    consecutive_rate_limits = 0
                WHERE tournament_id = $1 AND webhook_revision = $4
                ",
            )
            .bind(tournament_id.as_uuid())
            .bind(at)
            .bind(clip(error))
            .bind(revision),
        };
        query.execute(&self.pool).await.map_err(|e| db(&e))?;
        Ok(())
    }

    async fn list_deliveries(
        &self,
        target_kind: DeliveryTargetKind,
        target_id: Uuid,
        status: Option<DeliveryStatus>,
        limit: i64,
    ) -> Result<Vec<NotificationDelivery>, DomainError> {
        let rows = sqlx::query_as::<_, NotificationDeliveryRow>(
            r"
            SELECT * FROM notification_deliveries
            WHERE target_kind = $1 AND target_id = $2
              AND ($3::text IS NULL OR status = $3)
              AND kind <> 'legacy'
            ORDER BY created_at DESC, id DESC
            LIMIT $4
            ",
        )
        .bind(target_kind.as_str())
        .bind(target_id)
        .bind(status.map(DeliveryStatus::as_str))
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| db(&e))?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    async fn get_delivery(
        &self,
        target_kind: DeliveryTargetKind,
        target_id: Uuid,
        id: NotificationDeliveryId,
    ) -> Result<Option<NotificationDelivery>, DomainError> {
        let row = sqlx::query_as::<_, NotificationDeliveryRow>(
            r"
            SELECT * FROM notification_deliveries
            WHERE id = $3 AND target_kind = $1 AND target_id = $2 AND kind <> 'legacy'
            ",
        )
        .bind(target_kind.as_str())
        .bind(target_id)
        .bind(id.as_uuid())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| db(&e))?;
        Ok(row.map(Into::into))
    }

    async fn requeue_delivery(
        &self,
        target_kind: DeliveryTargetKind,
        target_id: Uuid,
        id: NotificationDeliveryId,
        now: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> Result<Option<NotificationDelivery>, DomainError> {
        let row = sqlx::query_as::<_, NotificationDeliveryRow>(
            r"
            UPDATE notification_deliveries
            SET status = 'pending', attempts = 0, next_attempt_at = $4, expires_at = $5,
                claimed_at = NULL, claim_token = NULL,
                -- To the back of the queue: a retried old post must not
                -- jump ahead of newer ones.
                created_at = clock_timestamp()
            WHERE id = $3 AND target_kind = $1 AND target_id = $2
              AND status IN ('failed', 'expired', 'skipped') AND kind <> 'legacy'
            RETURNING *
            ",
        )
        .bind(target_kind.as_str())
        .bind(target_id)
        .bind(id.as_uuid())
        .bind(now)
        .bind(expires_at)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| db(&e))?;
        Ok(row.map(Into::into))
    }

    async fn pending_deliveries(
        &self,
        target_kind: DeliveryTargetKind,
        target_id: Uuid,
    ) -> Result<i64, DomainError> {
        sqlx::query_scalar::<_, i64>(
            r"
            SELECT COUNT(*) FROM notification_deliveries
            WHERE target_kind = $1 AND target_id = $2 AND status IN ('pending', 'sending')
            ",
        )
        .bind(target_kind.as_str())
        .bind(target_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| db(&e))
    }

    async fn outbox_stats(&self) -> Result<OutboxStats, DomainError> {
        let (pending, oldest): (i64, Option<DateTime<Utc>>) = sqlx::query_as(
            r"
            SELECT COUNT(*), MIN(created_at) FROM notification_deliveries
            WHERE status IN ('pending', 'sending')
            ",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(|e| db(&e))?;
        Ok(OutboxStats {
            pending,
            oldest_pending_at: oldest,
        })
    }
}
