//! Turns match events into notifications for the people they concern.
//!
//! [`NotificationService::notify`] never fails: a notification that cannot be
//! written is logged and dropped, so whatever triggered it (a proposal, a
//! check-in window, a server coming up) is never held up or undone by it.

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use portal_core::errors::DomainError;
use portal_core::ids::{
    DisputeId, NotificationDeliveryId, NotificationId, ResultClaimId, ScheduleProposalId,
    TournamentId, TournamentMatchId, TournamentRegistrationId, UserId, VetoSessionId,
};
use tracing::warn;

use crate::entities::notification::{
    Audience, ChannelPostPayload, DeliveryStatus, DeliveryTargetKind, MatchNotificationContext,
    NewDelivery, NewNotification, Notification, NotificationDelivery, NotificationKind,
    TournamentNotificationSettings,
};
use crate::repositories::NotificationRepository;

/// Something that happened to a match that people should hear about.
#[derive(Debug, Clone)]
pub enum NotificationEvent {
    /// A side proposed (or counter-proposed) times; the other side answers.
    ProposalReceived {
        match_id: TournamentMatchId,
        proposal_id: ScheduleProposalId,
        proposed_by: TournamentRegistrationId,
        counter: bool,
    },
    /// The teams agreed a time.
    ProposalAccepted {
        match_id: TournamentMatchId,
        scheduled_at: DateTime<Utc>,
    },
    /// The other side turned the proposal down.
    ProposalRejected {
        match_id: TournamentMatchId,
        proposal_id: ScheduleProposalId,
        proposed_by: TournamentRegistrationId,
    },
    /// Nobody answered the proposal in time.
    ProposalExpired {
        match_id: TournamentMatchId,
        proposal_id: ScheduleProposalId,
        proposed_by: TournamentRegistrationId,
    },
    /// An organiser set or changed the match time.
    MatchTimeSet {
        match_id: TournamentMatchId,
        scheduled_at: DateTime<Utc>,
    },
    /// The check-in window is open (or its deadline moved).
    CheckinOpen {
        match_id: TournamentMatchId,
        deadline: DateTime<Utc>,
    },
    /// The window closes soon and this side has not checked in.
    CheckinReminder {
        match_id: TournamentMatchId,
        registration_id: TournamentRegistrationId,
        deadline: DateTime<Utc>,
    },
    /// The map veto has started.
    VetoStarted {
        match_id: TournamentMatchId,
        session_id: VetoSessionId,
    },
    /// The game server has the match loaded and players can connect.
    ServerReady {
        match_id: TournamentMatchId,
        reservation_id: uuid::Uuid,
    },
    /// No server was free; the match waits for one.
    ServerQueued {
        match_id: TournamentMatchId,
        reservation_id: uuid::Uuid,
    },
    /// A waiting match was given a server.
    ServerAssignedFromQueue {
        match_id: TournamentMatchId,
        reservation_id: uuid::Uuid,
    },
    /// A result was reported and waits for confirmation: by the other side
    /// of `reported_by`, or by both sides when the game server reported it.
    ResultToConfirm {
        match_id: TournamentMatchId,
        claim_id: ResultClaimId,
        reported_by: Option<TournamentRegistrationId>,
    },
    /// The match is decided (`completed` or `forfeit`). Other statuses are
    /// ignored, so callers can emit this after any settlement.
    ResultFinal { match_id: TournamentMatchId },
    /// An organiser ruled on a dispute.
    DisputeRuled {
        match_id: TournamentMatchId,
        dispute_id: DisputeId,
    },
    /// An organiser reset the match to be played again.
    MatchReset { match_id: TournamentMatchId },
    /// A map went live on the game server. For the channel only.
    MatchLive {
        match_id: TournamentMatchId,
        /// The server reservation that reported it. Part of the channel's
        /// key: a reset match replayed on a new server is posted again, a
        /// late or repeated report from the same reservation is not.
        reservation_id: uuid::Uuid,
        game_number: i32,
        map: Option<String>,
    },
    /// A map finished; the scores are participant 1's and participant 2's
    /// rounds. For the channel only.
    MapResult {
        match_id: TournamentMatchId,
        /// The reporting reservation (see `MatchLive`).
        reservation_id: uuid::Uuid,
        game_number: i32,
        map: Option<String>,
        participant1_score: i32,
        participant2_score: i32,
    },
    /// The game server reported the series over; the scores are maps won.
    /// For the channel only (the teams get `ResultToConfirm`).
    MatchFinished {
        match_id: TournamentMatchId,
        /// The reporting reservation (see `MatchLive`).
        reservation_id: uuid::Uuid,
        winner: TournamentRegistrationId,
        participant1_score: i32,
        participant2_score: i32,
    },
    /// A side added (or swapped in) a substitute for this match. Goes to
    /// the opponent.
    SubstitutionAdded {
        match_id: TournamentMatchId,
        substitution_id: uuid::Uuid,
        registration_id: TournamentRegistrationId,
        player_name: String,
        by_admin: bool,
    },
    /// A substitution could not be applied on the game server. Goes to the
    /// side that asked for it.
    SubstitutionFailed {
        match_id: TournamentMatchId,
        substitution_id: uuid::Uuid,
        registration_id: TournamentRegistrationId,
        player_name: String,
        reason: String,
    },
}

impl NotificationEvent {
    /// The match the event is about.
    #[must_use]
    pub const fn match_id(&self) -> TournamentMatchId {
        match self {
            Self::ProposalReceived { match_id, .. }
            | Self::ProposalAccepted { match_id, .. }
            | Self::ProposalRejected { match_id, .. }
            | Self::ProposalExpired { match_id, .. }
            | Self::MatchTimeSet { match_id, .. }
            | Self::CheckinOpen { match_id, .. }
            | Self::CheckinReminder { match_id, .. }
            | Self::VetoStarted { match_id, .. }
            | Self::ServerReady { match_id, .. }
            | Self::ServerQueued { match_id, .. }
            | Self::ServerAssignedFromQueue { match_id, .. }
            | Self::ResultToConfirm { match_id, .. }
            | Self::ResultFinal { match_id }
            | Self::DisputeRuled { match_id, .. }
            | Self::MatchLive { match_id, .. }
            | Self::MapResult { match_id, .. }
            | Self::MatchFinished { match_id, .. }
            | Self::MatchReset { match_id }
            | Self::SubstitutionAdded { match_id, .. }
            | Self::SubstitutionFailed { match_id, .. } => *match_id,
        }
    }
}

/// Everything a notification says, before recipients are resolved.
struct Draft {
    kind: NotificationKind,
    title: String,
    body: String,
    dedupe_key: String,
    /// The channel's own key when it differs from `dedupe_key`: two events
    /// that tell the channel the same thing share one.
    channel_key: Option<String>,
    recipients: Vec<TournamentRegistrationId>,
    audience: Audience,
}

/// A page of a user's notifications.
#[derive(Debug, Clone)]
pub struct NotificationPage {
    pub items: Vec<Notification>,
    pub unread_count: i64,
    pub has_more: bool,
}

/// Read notifications are kept this long.
const KEEP_READ_DAYS: i64 = 30;
/// Unread ones this long.
const KEEP_ANY_DAYS: i64 = 90;

/// Writes and reads notifications.
pub struct NotificationService<R: NotificationRepository> {
    repo: Arc<R>,
}

impl<R: NotificationRepository> Clone for NotificationService<R> {
    fn clone(&self) -> Self {
        Self {
            repo: Arc::clone(&self.repo),
        }
    }
}

/// "Sat 28 Nov 21:30 UTC".
fn when(t: DateTime<Utc>) -> String {
    t.format("%a %-d %b %H:%M UTC").to_string()
}

/// "21:30 UTC".
fn clock(t: DateTime<Utc>) -> String {
    t.format("%H:%M UTC").to_string()
}

impl<R: NotificationRepository> NotificationService<R> {
    /// Create the service.
    #[must_use]
    pub const fn new(repo: Arc<R>) -> Self {
        Self { repo }
    }

    /// The underlying repository.
    #[must_use]
    pub fn repo(&self) -> &Arc<R> {
        &self.repo
    }

    /// Record the event for everyone it concerns, and queue it for the
    /// tournament's Discord channel when it goes there and the channel is
    /// on.
    ///
    /// Returns whether a channel delivery was queued (the caller nudges the
    /// delivery worker). A repeat of an event queues nothing: the outbox
    /// keeps one delivery per channel and key. Never fails: errors are
    /// logged.
    pub async fn notify(&self, event: NotificationEvent) -> bool {
        match self.try_notify(&event).await {
            Ok(queued) => queued,
            Err(e) => {
                warn!(match_id = %event.match_id(), error = %e, "notification not recorded");
                false
            }
        }
    }

    async fn try_notify(&self, event: &NotificationEvent) -> Result<bool, DomainError> {
        let Some(ctx) = self.repo.match_context(event.match_id()).await? else {
            return Ok(false);
        };
        let Some(draft) = draft(event, &ctx) else {
            return Ok(false);
        };
        // The channel is told whether or not anybody is notified in the
        // app: a side with no members to notify, or an event that is for the
        // channel alone, must not silence it.
        let users = if draft.kind.channel_only() {
            Vec::new()
        } else {
            self.repo
                .recipients(&draft.recipients, draft.audience)
                .await?
        };
        if !users.is_empty() {
            let new = NewNotification {
                kind: draft.kind,
                title: draft.title.clone(),
                body: draft.body.clone(),
                link: Some(ctx.link()),
                tournament_id: Some(ctx.tournament_id),
                match_id: Some(ctx.match_id),
                dedupe_key: Some(draft.dedupe_key.clone()),
            };
            // Written independently of the channel delivery below: a crash
            // between the two is healed by the next repeat of the event,
            // because both are deduplicated on their own keys.
            self.repo.insert_for_users(&users, &new).await?;
        }
        if !draft.kind.goes_to_discord() {
            return Ok(false);
        }
        self.queue_channel_post(&ctx, draft).await
    }

    /// Queue `draft` for the tournament's channel if one is connected and
    /// posting is on. Events while posting is off are not kept for later.
    async fn queue_channel_post(
        &self,
        ctx: &MatchNotificationContext,
        draft: Draft,
    ) -> Result<bool, DomainError> {
        let on = self
            .repo
            .get_settings(ctx.tournament_id)
            .await?
            .is_some_and(|s| s.discord_enabled && s.has_webhook());
        if !on {
            return Ok(false);
        }
        let payload = ChannelPostPayload {
            tournament_name: ctx.tournament_name.clone(),
            title: draft.title,
            body: draft.body,
            link: ctx.link(),
        };
        let delivery = NewDelivery {
            target_kind: DeliveryTargetKind::TournamentChannel,
            target_id: ctx.tournament_id.as_uuid(),
            kind: draft.kind,
            payload: serde_json::to_value(&payload)
                .map_err(|e| DomainError::Internal(e.to_string()))?,
            dedupe_key: draft.channel_key.unwrap_or(draft.dedupe_key),
            expires_at: Utc::now() + draft.kind.channel_ttl(),
        };
        self.repo.enqueue_delivery(&delivery).await
    }

    /// Remind every side whose check-in window closes within `within` and
    /// that has not checked in. Each side is reminded once per match.
    /// Returns how many channel posts were queued.
    pub async fn remind_check_ins(&self, now: DateTime<Utc>, within: Duration) -> usize {
        let candidates = match self
            .repo
            .check_in_reminder_candidates(now, now + within)
            .await
        {
            Ok(c) => c,
            Err(e) => {
                warn!(error = %e, "could not list check-in reminders");
                return 0;
            }
        };
        let mut queued = 0;
        for c in candidates {
            if self
                .notify(NotificationEvent::CheckinReminder {
                    match_id: c.match_id,
                    registration_id: c.registration_id,
                    deadline: c.deadline,
                })
                .await
            {
                queued += 1;
            }
        }
        queued
    }

    /// A page of the user's notifications, newest first.
    pub async fn list(
        &self,
        user_id: UserId,
        unread_only: bool,
        limit: i64,
        before: Option<NotificationId>,
    ) -> Result<NotificationPage, DomainError> {
        let limit = limit.clamp(1, 100);
        let mut items = self
            .repo
            .list_for_user(user_id, unread_only, limit + 1, before)
            .await?;
        let has_more = items.len() > usize::try_from(limit).unwrap_or(usize::MAX);
        items.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        let (unread_count, _) = self.repo.unread_count(user_id).await?;
        Ok(NotificationPage {
            items,
            unread_count,
            has_more,
        })
    }

    /// Unread count and the newest unread id.
    pub async fn unread_count(
        &self,
        user_id: UserId,
    ) -> Result<(i64, Option<NotificationId>), DomainError> {
        self.repo.unread_count(user_id).await
    }

    /// Mark some (or all) of the user's notifications read.
    pub async fn mark_read(
        &self,
        user_id: UserId,
        ids: Option<&[NotificationId]>,
    ) -> Result<u64, DomainError> {
        self.repo.mark_read(user_id, ids, Utc::now()).await
    }

    /// Delete old notifications. Never fails: errors are logged.
    pub async fn sweep(&self, now: DateTime<Utc>) -> u64 {
        match self
            .repo
            .delete_expired(
                now - Duration::days(KEEP_READ_DAYS),
                now - Duration::days(KEEP_ANY_DAYS),
            )
            .await
        {
            Ok(n) => n,
            Err(e) => {
                warn!(error = %e, "notification retention sweep failed");
                0
            }
        }
    }

    /// A tournament's delivery settings.
    pub async fn settings(
        &self,
        tournament_id: TournamentId,
    ) -> Result<Option<TournamentNotificationSettings>, DomainError> {
        self.repo.get_settings(tournament_id).await
    }

    /// Save a tournament's delivery settings. The URL must be a Discord
    /// webhook.
    pub async fn save_settings(
        &self,
        tournament_id: TournamentId,
        discord_enabled: bool,
        webhook: Option<Option<String>>,
        updated_by: UserId,
    ) -> Result<TournamentNotificationSettings, DomainError> {
        let webhook = match webhook {
            Some(Some(url)) if url.trim().is_empty() => Some(None),
            Some(Some(url)) => {
                validate_webhook_url(url.trim())?;
                Some(Some(url.trim().to_string()))
            }
            other => other,
        };
        let current = self.repo.get_settings(tournament_id).await?;
        let will_have_url = match &webhook {
            Some(url) => url.is_some(),
            None => current
                .as_ref()
                .is_some_and(TournamentNotificationSettings::has_webhook),
        };
        if discord_enabled && !will_have_url {
            return Err(DomainError::InvalidState(
                "Add a Discord webhook URL before turning Discord on".to_string(),
            ));
        }
        self.repo
            .upsert_settings(tournament_id, discord_enabled, webhook, updated_by)
            .await
    }
}

impl<R: NotificationRepository> NotificationService<R> {
    /// How many of the tournament channel's posts are waiting to be sent.
    pub async fn pending_channel_posts(
        &self,
        tournament_id: TournamentId,
    ) -> Result<i64, DomainError> {
        self.repo
            .pending_deliveries(
                DeliveryTargetKind::TournamentChannel,
                tournament_id.as_uuid(),
            )
            .await
    }

    /// The tournament channel's recent deliveries, newest first.
    pub async fn channel_deliveries(
        &self,
        tournament_id: TournamentId,
        status: Option<DeliveryStatus>,
        limit: i64,
    ) -> Result<Vec<NotificationDelivery>, DomainError> {
        self.repo
            .list_deliveries(
                DeliveryTargetKind::TournamentChannel,
                tournament_id.as_uuid(),
                status,
                limit.clamp(1, 100),
            )
            .await
    }

    /// Send a failed, expired or skipped channel post again, now. It gets
    /// a fresh time-to-live from now, as for its kind.
    ///
    /// # Errors
    ///
    /// `LookupFailed` (404) when the tournament has no such delivery,
    /// `Conflict` (409) when it is not failed, expired or skipped.
    pub async fn retry_channel_delivery(
        &self,
        tournament_id: TournamentId,
        id: NotificationDeliveryId,
        now: DateTime<Utc>,
    ) -> Result<NotificationDelivery, DomainError> {
        let target = DeliveryTargetKind::TournamentChannel;
        let current = self
            .repo
            .get_delivery(target, tournament_id.as_uuid(), id)
            .await?
            .ok_or_else(|| DomainError::LookupFailed {
                resource: "notification delivery",
                query: id.to_string(),
            })?;
        if !current.status.retryable() {
            return Err(DomainError::Conflict(format!(
                "Only failed, expired or skipped deliveries can be retried; this one is {}",
                current.status.as_str()
            )));
        }
        let ttl = current
            .kind
            .parse::<NotificationKind>()
            .map_or(Duration::hours(1), NotificationKind::channel_ttl);
        self.repo
            .requeue_delivery(target, tournament_id.as_uuid(), id, now, now + ttl)
            .await?
            .ok_or_else(|| {
                DomainError::Conflict("The delivery changed meanwhile; reload".to_string())
            })
    }
}

/// Accept only Discord webhook URLs.
///
/// # Errors
///
/// `Validation` when the URL is not a Discord webhook.
pub fn validate_webhook_url(url: &str) -> Result<(), DomainError> {
    let ok = url.len() <= 512
        && !url.chars().any(char::is_whitespace)
        && [
            "https://discord.com/api/webhooks/",
            "https://discordapp.com/api/webhooks/",
        ]
        .iter()
        .any(|p| url.starts_with(p) && url.len() > p.len());
    if ok {
        Ok(())
    } else {
        Err(DomainError::InvalidState(
            "The webhook URL must be a Discord webhook (https://discord.com/api/webhooks/…)"
                .to_string(),
        ))
    }
}

/// The channel's key for a match result: the same for the game server's
/// report and for the confirmed result, so the channel is told once unless
/// the result changed in between.
///
/// It includes the match's latest server reservation, so a match that was
/// reset and played again on a new server is announced again.
fn result_channel_key(
    ctx: &MatchNotificationContext,
    play: &str,
    winner: TournamentRegistrationId,
    score1: i32,
    score2: i32,
) -> String {
    format!(
        "result:{}:{play}:{winner}:{}-{}",
        ctx.match_id,
        score1.max(score2),
        score1.min(score2)
    )
}

/// `before` + the map's name + `after`, or nothing when it is unknown.
fn map_suffix(map: Option<&str>, before: &str, after: &str) -> String {
    map.map(str::trim)
        .filter(|m| !m.is_empty())
        .map(|m| format!("{before}{m}{after}"))
        .unwrap_or_default()
}

/// The text and audience of an event, or `None` when it concerns nobody.
#[allow(clippy::too_many_lines)]
fn draft(event: &NotificationEvent, ctx: &MatchNotificationContext) -> Option<Draft> {
    let fixture = ctx.fixture();
    let round = ctx.round;
    let both = ctx.participants();
    let d = match event {
        NotificationEvent::ProposalReceived {
            proposal_id,
            proposed_by,
            counter,
            ..
        } => {
            let to = ctx.opponent_of(*proposed_by)?;
            let who = ctx.name_of(*proposed_by);
            Draft {
                kind: NotificationKind::ProposalReceived,
                title: if *counter {
                    "New times suggested".to_string()
                } else {
                    "New match time proposed".to_string()
                },
                body: format!(
                    "{who} proposed times for {fixture} (round {round}). Accept one, or suggest others."
                ),
                dedupe_key: format!("proposal:{proposal_id}"),
                channel_key: None,
                recipients: vec![to],
                audience: Audience::Schedulers,
            }
        }
        NotificationEvent::ProposalAccepted { scheduled_at, .. } => Draft {
            kind: NotificationKind::ProposalAccepted,
            title: "Match time agreed".to_string(),
            body: format!(
                "{fixture} (round {round}) is set for {}. Check-in opens 15 minutes before.",
                when(*scheduled_at)
            ),
            dedupe_key: format!("scheduled:{}:{}", ctx.match_id, scheduled_at.timestamp()),
            channel_key: None,
            recipients: both,
            audience: Audience::Roster,
        },
        NotificationEvent::ProposalRejected {
            proposal_id,
            proposed_by,
            ..
        } => Draft {
            kind: NotificationKind::ProposalRejected,
            title: "Proposed times turned down".to_string(),
            body: format!(
                "Your opponent turned down the times proposed for {fixture} (round {round}). Propose other times."
            ),
            dedupe_key: format!("proposal_rejected:{proposal_id}"),
            channel_key: None,
            recipients: vec![*proposed_by],
            audience: Audience::Schedulers,
        },
        NotificationEvent::ProposalExpired {
            proposal_id,
            proposed_by,
            ..
        } => Draft {
            kind: NotificationKind::ProposalExpired,
            title: "Proposal expired".to_string(),
            body: format!(
                "Nobody answered the times proposed for {fixture} (round {round}). Propose again, or ask an organiser."
            ),
            dedupe_key: format!("proposal_expired:{proposal_id}"),
            channel_key: None,
            recipients: vec![*proposed_by],
            audience: Audience::Schedulers,
        },
        NotificationEvent::MatchTimeSet { scheduled_at, .. } => Draft {
            kind: NotificationKind::MatchTimeSet,
            title: "Match time set".to_string(),
            body: format!(
                "An organiser set {fixture} (round {round}) for {}. Check-in opens 15 minutes before.",
                when(*scheduled_at)
            ),
            dedupe_key: format!("scheduled:{}:{}", ctx.match_id, scheduled_at.timestamp()),
            channel_key: None,
            recipients: both,
            audience: Audience::Roster,
        },
        NotificationEvent::CheckinOpen { deadline, .. } => Draft {
            kind: NotificationKind::CheckinOpen,
            title: "Check-in is open".to_string(),
            body: format!(
                "Check in for {fixture} (round {round}) by {}. A side that doesn't is forfeited.",
                clock(*deadline)
            ),
            dedupe_key: format!("checkin_open:{}:{}", ctx.match_id, deadline.timestamp()),
            channel_key: None,
            recipients: both,
            audience: Audience::Schedulers,
        },
        NotificationEvent::CheckinReminder {
            registration_id,
            deadline,
            ..
        } => Draft {
            kind: NotificationKind::CheckinReminder,
            title: "Check in now".to_string(),
            body: format!(
                "{} has not checked in for {fixture} (round {round}). Check-in closes at {}.",
                ctx.name_of(*registration_id),
                clock(*deadline)
            ),
            dedupe_key: format!("checkin_reminder:{}:{registration_id}", ctx.match_id),
            channel_key: None,
            recipients: vec![*registration_id],
            audience: Audience::Schedulers,
        },
        NotificationEvent::VetoStarted { session_id, .. } => Draft {
            kind: NotificationKind::VetoStarted,
            title: "Map veto started".to_string(),
            body: format!("The map veto for {fixture} (round {round}) has started."),
            dedupe_key: format!("veto:{session_id}"),
            channel_key: None,
            recipients: both,
            audience: Audience::Schedulers,
        },
        NotificationEvent::ServerReady { reservation_id, .. } => Draft {
            kind: NotificationKind::ServerReady,
            title: "Server ready".to_string(),
            body: format!(
                "The game server for {fixture} (round {round}) is ready. Connect from the match page."
            ),
            dedupe_key: format!("server_ready:{reservation_id}"),
            channel_key: None,
            recipients: both,
            audience: Audience::Roster,
        },
        NotificationEvent::ServerQueued { reservation_id, .. } => Draft {
            kind: NotificationKind::ServerQueued,
            title: "Waiting for a game server".to_string(),
            body: format!(
                "Every game server is busy. {fixture} (round {round}) gets the next free one."
            ),
            dedupe_key: format!("server_queued:{reservation_id}"),
            channel_key: None,
            recipients: both,
            audience: Audience::Schedulers,
        },
        NotificationEvent::ServerAssignedFromQueue { reservation_id, .. } => Draft {
            kind: NotificationKind::ServerAssignedFromQueue,
            title: "Game server free".to_string(),
            body: format!(
                "A game server is now loading {fixture} (round {round}). Connect details appear on the match page shortly."
            ),
            dedupe_key: format!("server_assigned:{reservation_id}"),
            channel_key: None,
            recipients: both,
            audience: Audience::Roster,
        },
        NotificationEvent::ResultToConfirm {
            claim_id,
            reported_by,
            ..
        } => {
            let (recipients, body) = match reported_by {
                Some(reg) => (
                    vec![ctx.opponent_of(*reg)?],
                    format!(
                        "{} reported a result for {fixture} (round {round}). Confirm it, or dispute it.",
                        ctx.name_of(*reg)
                    ),
                ),
                None => (
                    both,
                    format!(
                        "The game server reported the result of {fixture} (round {round}). It becomes final unless disputed."
                    ),
                ),
            };
            Draft {
                kind: NotificationKind::ResultToConfirm,
                title: "Result to confirm".to_string(),
                body,
                dedupe_key: format!("claim:{claim_id}"),
                channel_key: None,
                recipients,
                audience: Audience::Schedulers,
            }
        }
        NotificationEvent::ResultFinal { .. } => {
            let status = ctx.status.as_str();
            if status != "completed" && status != "forfeit" {
                return None;
            }
            let body = match (
                ctx.winner_registration_id,
                ctx.participant1_score,
                ctx.participant2_score,
            ) {
                (Some(w), Some(a), Some(b)) => format!(
                    "{fixture} (round {round}) is final: {} won {}-{}{}.",
                    ctx.name_of(w),
                    a.max(b),
                    a.min(b),
                    if status == "forfeit" {
                        " by forfeit"
                    } else {
                        ""
                    }
                ),
                _ => format!("{fixture} (round {round}) is over."),
            };
            // The channel already heard this result if the game server
            // reported it (`MatchFinished`) and nothing changed since.
            let channel_key = match (
                ctx.winner_registration_id,
                ctx.participant1_score,
                ctx.participant2_score,
            ) {
                (Some(w), Some(a), Some(b)) if status == "completed" => {
                    Some(result_channel_key(ctx, &ctx.play_key(), w, a, b))
                }
                _ => None,
            };
            Draft {
                kind: NotificationKind::ResultFinal,
                title: "Match result final".to_string(),
                body,
                dedupe_key: format!("final:{}:{status}", ctx.match_id),
                channel_key,
                recipients: both,
                audience: Audience::Roster,
            }
        }
        NotificationEvent::DisputeRuled { dispute_id, .. } => Draft {
            kind: NotificationKind::DisputeRuled,
            title: "Dispute ruled".to_string(),
            body: format!(
                "An organiser ruled on the dispute for {fixture} (round {round}). See the match page."
            ),
            dedupe_key: format!("dispute:{dispute_id}"),
            channel_key: None,
            recipients: both,
            audience: Audience::Roster,
        },
        NotificationEvent::MatchReset { .. } => Draft {
            kind: NotificationKind::MatchReset,
            title: "Match reset".to_string(),
            body: format!(
                "An organiser reset {fixture} (round {round}). It will be scheduled and played again."
            ),
            dedupe_key: format!("reset:{}:{}", ctx.match_id, Utc::now().timestamp()),
            channel_key: None,
            recipients: both,
            audience: Audience::Roster,
        },
        NotificationEvent::MatchLive {
            game_number,
            map,
            reservation_id,
            ..
        } => {
            let on = map_suffix(map.as_deref(), " on ", "");
            let (title, body) = if *game_number <= 1 {
                (
                    "Match live".to_string(),
                    format!("{fixture} (round {round}) is live{on}."),
                )
            } else {
                (
                    format!("Map {game_number} live"),
                    format!("Map {game_number} of {fixture} (round {round}) is live{on}."),
                )
            };
            Draft {
                kind: NotificationKind::MatchLive,
                title,
                body,
                // Per reservation: a reset match replayed on a new server
                // goes live again.
                dedupe_key: format!("live:{}:{reservation_id}:{game_number}", ctx.match_id),
                channel_key: None,
                recipients: both,
                audience: Audience::Roster,
            }
        }
        NotificationEvent::MapResult {
            game_number,
            map,
            reservation_id,
            participant1_score,
            participant2_score,
            ..
        } => {
            let (a, b) = (*participant1_score, *participant2_score);
            let winner = if a > b {
                ctx.participant1_registration_id
            } else {
                ctx.participant2_registration_id
            }?;
            if a == b {
                return None;
            }
            Draft {
                kind: NotificationKind::MapResult,
                title: "Map result".to_string(),
                body: format!(
                    "Map {game_number}{} of {fixture} (round {round}): {} won {}-{}.",
                    map_suffix(map.as_deref(), " (", ")"),
                    ctx.name_of(winner),
                    a.max(b),
                    a.min(b)
                ),
                dedupe_key: format!("map:{}:{reservation_id}:{game_number}", ctx.match_id),
                channel_key: None,
                recipients: both,
                audience: Audience::Roster,
            }
        }
        NotificationEvent::MatchFinished {
            winner,
            reservation_id,
            participant1_score,
            participant2_score,
            ..
        } => {
            let (a, b) = (*participant1_score, *participant2_score);
            Draft {
                kind: NotificationKind::MatchFinished,
                title: "Match finished".to_string(),
                body: format!(
                    "{fixture} (round {round}) has finished: {} won {}-{}. The result becomes final unless disputed.",
                    ctx.name_of(*winner),
                    a.max(b),
                    a.min(b)
                ),
                dedupe_key: result_channel_key(ctx, &reservation_id.to_string(), *winner, a, b),
                channel_key: None,
                recipients: both,
                audience: Audience::Roster,
            }
        }
        NotificationEvent::SubstitutionAdded {
            substitution_id,
            registration_id,
            player_name,
            by_admin,
            ..
        } => Draft {
            kind: NotificationKind::SubstitutionAdded,
            title: "Substitute added".to_string(),
            body: if *by_admin {
                format!(
                    "An organiser added {player_name} to {} as a substitute for {fixture} \
                     (round {round}).",
                    ctx.name_of(*registration_id)
                )
            } else {
                format!(
                    "{} added {player_name} as a substitute for {fixture} (round {round}).",
                    ctx.name_of(*registration_id)
                )
            },
            dedupe_key: format!("sub_added:{substitution_id}"),
            channel_key: None,
            recipients: vec![ctx.opponent_of(*registration_id)?],
            audience: Audience::Schedulers,
        },
        NotificationEvent::SubstitutionFailed {
            substitution_id,
            registration_id,
            player_name,
            reason,
            ..
        } => Draft {
            kind: NotificationKind::SubstitutionFailed,
            title: "Substitution failed".to_string(),
            body: format!(
                "The game server did not take the substitution of {player_name} for {fixture} \
                 (round {round}): {reason}. Ask an organiser to sort it out."
            ),
            dedupe_key: format!("sub_failed:{substitution_id}"),
            channel_key: None,
            recipients: vec![*registration_id],
            audience: Audience::Schedulers,
        },
    };
    if d.recipients.is_empty() {
        return None;
    }
    Some(d)
}

#[cfg(test)]
mod tests {
    use super::validate_webhook_url;

    #[test]
    fn webhook_must_be_discord() {
        assert!(validate_webhook_url("https://discord.com/api/webhooks/1/abc").is_ok());
        assert!(validate_webhook_url("https://discordapp.com/api/webhooks/1/abc").is_ok());
        assert!(validate_webhook_url("https://discord.com/api/webhooks/").is_err());
        assert!(validate_webhook_url("http://discord.com/api/webhooks/1/abc").is_err());
        assert!(validate_webhook_url("https://evil.example/api/webhooks/1").is_err());
        assert!(validate_webhook_url("https://discord.com.evil.example/api/webhooks/1").is_err());
    }
}
