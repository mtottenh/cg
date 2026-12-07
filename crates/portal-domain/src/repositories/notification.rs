//! Notification repository trait.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use portal_core::errors::DomainError;
use portal_core::ids::{
    NotificationDeliveryId, NotificationId, TournamentId, TournamentMatchId,
    TournamentRegistrationId, UserId,
};

use crate::entities::notification::{
    Audience, ChannelOutcome, CheckInReminderCandidate, DeliveryResult, DeliveryStatus,
    DeliveryTargetKind, MatchNotificationContext, NewDelivery, NewNotification, Notification,
    NotificationDelivery, OutboxStats, TournamentNotificationSettings,
};

/// Storage for notifications and their delivery settings.
#[async_trait]
pub trait NotificationRepository: Send + Sync + 'static {
    /// The match, its tournament and both sides, or `None` if it is gone.
    async fn match_context(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Option<MatchNotificationContext>, DomainError>;

    /// The users a notification for these registrations goes to, without
    /// duplicates.
    async fn recipients(
        &self,
        registration_ids: &[TournamentRegistrationId],
        audience: Audience,
    ) -> Result<Vec<UserId>, DomainError>;

    /// Write one copy for each user. A user who already has a notification
    /// with the same `dedupe_key` is skipped. Returns the users written for.
    async fn insert_for_users(
        &self,
        user_ids: &[UserId],
        notification: &NewNotification,
    ) -> Result<Vec<UserId>, DomainError>;

    /// A user's notifications, newest first, older than `before` when given.
    async fn list_for_user(
        &self,
        user_id: UserId,
        unread_only: bool,
        limit: i64,
        before: Option<NotificationId>,
    ) -> Result<Vec<Notification>, DomainError>;

    /// How many unread notifications the user has, and the newest unread id.
    async fn unread_count(
        &self,
        user_id: UserId,
    ) -> Result<(i64, Option<NotificationId>), DomainError>;

    /// Mark the user's notifications read: those listed, or all when `ids`
    /// is `None`. Other users' notifications are never touched.
    async fn mark_read(
        &self,
        user_id: UserId,
        ids: Option<&[NotificationId]>,
        now: DateTime<Utc>,
    ) -> Result<u64, DomainError>;

    /// Delete read notifications older than `read_before`, and any older than
    /// `any_before`, along with finished deliveries older than `read_before`.
    async fn delete_expired(
        &self,
        read_before: DateTime<Utc>,
        any_before: DateTime<Utc>,
    ) -> Result<u64, DomainError>;

    /// Sides of open check-in windows closing by `until` that have not
    /// checked in.
    async fn check_in_reminder_candidates(
        &self,
        now: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<Vec<CheckInReminderCandidate>, DomainError>;

    /// A tournament's delivery settings, if any were saved.
    async fn get_settings(
        &self,
        tournament_id: TournamentId,
    ) -> Result<Option<TournamentNotificationSettings>, DomainError>;

    /// Save a tournament's delivery settings. `webhook` is `None` to keep the
    /// stored URL, `Some(None)` to clear it. Saving a URL clears a broken
    /// mark.
    async fn upsert_settings(
        &self,
        tournament_id: TournamentId,
        discord_enabled: bool,
        webhook: Option<Option<String>>,
        updated_by: UserId,
    ) -> Result<TournamentNotificationSettings, DomainError>;

    // ------------------------------------------------------------------
    // Delivery outbox
    // ------------------------------------------------------------------

    /// Queue a delivery. False when the target already has one with the
    /// same `dedupe_key` (in any state): nothing is queued twice.
    async fn enqueue_delivery(&self, delivery: &NewDelivery) -> Result<bool, DomainError>;

    /// Mark pending deliveries past `expires_at` as `expired`; returns their
    /// kinds.
    async fn expire_deliveries(&self, now: DateTime<Utc>) -> Result<Vec<String>, DomainError>;

    /// Put deliveries claimed longer than `stale_after` ago (by the
    /// database's clock) and never finished back to `pending`: their worker
    /// died mid-send. Their lease is void.
    async fn release_stale_deliveries(
        &self,
        stale_after: chrono::Duration,
    ) -> Result<u64, DomainError>;

    /// Claim up to `limit` deliveries to send now, marking them `sending`
    /// with a fresh lease (`claim_token`, `claimed_at` from the database's
    /// clock): for each target, its oldest pending delivery, when it is due
    /// at `now`, the target has nothing else in flight and its webhook is
    /// not broken. One per target, so a target's posts go out in the order
    /// they were queued.
    async fn claim_deliveries(
        &self,
        now: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<NotificationDelivery>, DomainError>;

    /// Record how a claimed delivery's attempt ended — only if the claim
    /// under `claim_token` is still current. False (and nothing changed)
    /// when the lease was lost: the claim went stale and was taken again.
    async fn finish_delivery(
        &self,
        id: NotificationDeliveryId,
        claim_token: uuid::Uuid,
        result: &DeliveryResult,
    ) -> Result<bool, DomainError>;

    /// Mark the tournament's webhook broken (Discord said it is gone) if
    /// its URL is still at `revision`, the one that was sent to.
    async fn mark_webhook_broken(
        &self,
        tournament_id: TournamentId,
        revision: i32,
        reason: &str,
        at: DateTime<Utc>,
    ) -> Result<(), DomainError>;

    /// Record a send to the tournament's channel (webhook `revision`) for
    /// its delivery health.
    async fn record_channel_outcome(
        &self,
        tournament_id: TournamentId,
        revision: i32,
        at: DateTime<Utc>,
        outcome: ChannelOutcome<'_>,
    ) -> Result<(), DomainError>;

    /// A target's deliveries, newest first.
    async fn list_deliveries(
        &self,
        target_kind: DeliveryTargetKind,
        target_id: uuid::Uuid,
        status: Option<DeliveryStatus>,
        limit: i64,
    ) -> Result<Vec<NotificationDelivery>, DomainError>;

    /// One of a target's deliveries.
    async fn get_delivery(
        &self,
        target_kind: DeliveryTargetKind,
        target_id: uuid::Uuid,
        id: NotificationDeliveryId,
    ) -> Result<Option<NotificationDelivery>, DomainError>;

    /// Queue a finished delivery again (`failed`, `expired`, `skipped`), due
    /// now, expiring at `expires_at`, at the back of its target's queue (so
    /// it does not jump ahead of newer posts). `None` when it is not one of
    /// those.
    async fn requeue_delivery(
        &self,
        target_kind: DeliveryTargetKind,
        target_id: uuid::Uuid,
        id: NotificationDeliveryId,
        now: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> Result<Option<NotificationDelivery>, DomainError>;

    /// How many of a target's deliveries are waiting (`pending`/`sending`).
    async fn pending_deliveries(
        &self,
        target_kind: DeliveryTargetKind,
        target_id: uuid::Uuid,
    ) -> Result<i64, DomainError>;

    /// The whole outbox's backlog.
    async fn outbox_stats(&self) -> Result<OutboxStats, DomainError>;
}
