//! Notification delivery: the in-app record, plus the tournament's Discord
//! channel when an organiser has connected one.
//!
//! [`Notifier::emit`] is called after whatever triggered the event has been
//! written. It never fails and never waits on Discord: the in-app rows are
//! written inline, and a Discord post is written to the
//! `notification_deliveries` outbox. The delivery worker
//! ([`spawn_delivery_task`], one pass = [`Notifier::run_delivery_pass`])
//! sends what is due:
//!
//! - **at least once**: a post survives a restart; one claimed by a worker
//!   that died is released after [`STALE_CLAIM`];
//! - **in order per channel**: only a channel's oldest waiting post is ever
//!   sent, so a map result never overtakes the "match live" before it;
//! - **retries** a timeout or 5xx with exponential backoff and jitter, up to
//!   [`MAX_ATTEMPTS`], and drops posts past their kind's time-to-live;
//! - **rate limits**: a 429's `retry_after` and the `X-RateLimit-*` budget
//!   are honoured before sending, not discovered by being refused;
//! - **dead webhooks**: 401/403/404 marks the webhook broken; nothing more is
//!   sent to it (each refusal counts towards Discord's invalid-request ban)
//!   until an organiser saves a new URL.
//!
//! `DISCORD_DELIVERY_ENABLED=false` stops sending (posts still queue, and
//! expire if it stays off). Webhook URLs and tokens are never logged.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use dashmap::DashMap;
use futures_util::future::join_all;
use portal_core::TournamentId;
use portal_db::PgNotificationRepository;
use portal_discord::{ChannelPost, SendOutcome, WebhookClient, channel_message};
use portal_domain::entities::notification::{
    BROKEN_WEBHOOK_DELETED, BROKEN_WEBHOOK_UNAUTHORIZED, ChannelOutcome, ChannelPostPayload,
    DeliveryResult, DeliveryStatus, DeliveryTargetKind, NotificationDelivery,
    RATE_LIMIT_BREAKER_THRESHOLD, rate_limit_breaker_wait,
};
use portal_domain::repositories::NotificationRepository as _;
use portal_domain::services::{NotificationEvent, NotificationService};
use rand::Rng as _;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::observability;
use crate::state::AppState;

/// How close to the deadline a side that has not checked in is reminded.
const REMINDER_WINDOW_MINUTES: i64 = 10;
/// How often the worker looks for due posts when nothing nudges it (posts
/// queued before a restart, retries coming due).
const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Posts claimed per pass (each from a different channel).
const BATCH: i64 = 20;
/// Passes per drain, so a long backlog cannot hold the worker for ever.
const MAX_PASSES_PER_DRAIN: usize = 50;
/// A failed attempt is retried until this many have failed.
pub const MAX_ATTEMPTS: i32 = 8;
/// First retry delay; doubles per failure up to [`MAX_BACKOFF`].
const BASE_BACKOFF: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(600);
/// A claim older than this belongs to a worker that died mid-send. Far
/// longer than one send can take (5 s timeout).
pub const STALE_CLAIM: Duration = Duration::from_secs(120);
/// Between two test messages to the same tournament's webhook.
pub const TEST_COOLDOWN: Duration = Duration::from_secs(30);
/// How long a broken or undecryptable channel's head waits before it is
/// looked at again.
const PARKED_RETRY: chrono::Duration = chrono::Duration::minutes(5);

/// The app's notification service over Postgres.
pub type AppNotificationService = NotificationService<PgNotificationRepository>;

/// Server-wide delivery switches.
#[derive(Debug, Clone, Copy)]
pub struct DeliveryConfig {
    /// `DISCORD_DELIVERY_ENABLED` (default true): the kill switch.
    pub enabled: bool,
}

impl DeliveryConfig {
    /// Read `DISCORD_DELIVERY_ENABLED`; anything but `false`/`0`/`no`/`off`
    /// (or unset) means on.
    #[must_use]
    pub fn from_env() -> Self {
        let enabled = std::env::var("DISCORD_DELIVERY_ENABLED").map_or(true, |v| {
            !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "false" | "0" | "no" | "off"
            )
        });
        Self { enabled }
    }
}

/// What one delivery pass did, for logs and tests.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryPassSummary {
    /// Deliveries claimed and attempted (or deferred).
    pub claimed: u32,
    pub sent: u32,
    /// Back to pending: a failure to retry, or a rate-limit wait.
    pub retried: u32,
    pub failed: u32,
    pub skipped: u32,
    pub expired: u32,
    /// Stale claims put back to pending.
    pub released: u32,
    /// Webhooks found deleted or revoked this pass.
    pub webhooks_broken: u32,
    /// True when `DISCORD_DELIVERY_ENABLED` is off and nothing was done.
    pub paused: bool,
}

impl DeliveryPassSummary {
    fn add(&mut self, other: Self) {
        self.claimed += other.claimed;
        self.sent += other.sent;
        self.retried += other.retried;
        self.failed += other.failed;
        self.skipped += other.skipped;
        self.expired += other.expired;
        self.released += other.released;
        self.webhooks_broken += other.webhooks_broken;
        self.paused |= other.paused;
    }
}

/// Why a test message was not sent.
#[derive(Debug, Clone)]
pub enum TestSendError {
    /// Tested less than [`TEST_COOLDOWN`] ago; try again after this long.
    CoolingDown(Duration),
    /// No webhook is stored, or it cannot be decrypted.
    NoWebhook,
}

/// Writes notifications, queues the Discord-worthy ones and delivers them.
#[derive(Clone)]
pub struct Notifier {
    pub service: AppNotificationService,
    client: Arc<WebhookClient>,
    /// `PORTAL_PUBLIC_URL`, for links in Discord posts.
    public_url: Option<Arc<str>>,
    config: DeliveryConfig,
    /// Wakes the delivery worker when something is queued.
    wake: Arc<Notify>,
    /// When each tournament last sent a test message.
    test_sent: Arc<DashMap<TournamentId, Instant>>,
}

impl Notifier {
    /// Build from the environment. Nothing is required: without
    /// `PORTAL_PUBLIC_URL` Discord posts carry no link.
    #[must_use]
    pub fn from_env(repo: Arc<PgNotificationRepository>) -> Self {
        let public_url = std::env::var("PORTAL_PUBLIC_URL")
            .ok()
            .map(|v| v.trim().trim_end_matches('/').to_string())
            .filter(|v| !v.is_empty())
            .map(Arc::from);
        Self::new(repo, public_url, DeliveryConfig::from_env())
    }

    /// Build with explicit settings.
    #[must_use]
    pub fn new(
        repo: Arc<PgNotificationRepository>,
        public_url: Option<Arc<str>>,
        config: DeliveryConfig,
    ) -> Self {
        Self {
            service: NotificationService::new(repo),
            client: Arc::new(WebhookClient::new()),
            public_url,
            config,
            wake: Arc::new(Notify::new()),
            test_sent: Arc::new(DashMap::new()),
        }
    }

    /// The kill switch's state.
    #[must_use]
    pub const fn delivery_enabled(&self) -> bool {
        self.config.enabled
    }

    /// Send Discord posts to `base` instead of `https://discord.com`.
    /// For tests only.
    pub fn redirect_discord_for_tests(&self, base: &str) {
        self.client.redirect_for_tests(base);
    }

    /// Record the event, and queue it for the tournament's Discord channel
    /// when it goes there.
    pub async fn emit(&self, event: NotificationEvent) {
        if self.service.notify(event).await {
            self.wake.notify_one();
        }
    }

    /// Remind sides that have not checked in and whose window closes soon.
    pub async fn remind_check_ins(&self) {
        let queued = self
            .service
            .remind_check_ins(
                Utc::now(),
                chrono::Duration::minutes(REMINDER_WINDOW_MINUTES),
            )
            .await;
        if queued > 0 {
            self.wake.notify_one();
        }
    }

    /// Nudge the worker (after an organiser re-queued a delivery).
    pub fn wake_worker(&self) {
        self.wake.notify_one();
    }

    /// Delete old notifications and finished deliveries.
    pub async fn sweep(&self) {
        let n = self.service.sweep(Utc::now()).await;
        if n > 0 {
            info!(deleted = n, "notification retention sweep");
        }
    }

    // ------------------------------------------------------------------
    // Test message
    // ------------------------------------------------------------------

    /// Send the organiser's test message to the tournament's webhook, at
    /// most once per [`TEST_COOLDOWN`]. A webhook Discord says is gone is
    /// marked broken, as for any post.
    ///
    /// # Errors
    ///
    /// [`TestSendError`] when nothing was sent.
    pub async fn send_test(
        &self,
        tournament_id: TournamentId,
        tournament_name: &str,
    ) -> Result<SendOutcome, TestSendError> {
        let settings = self
            .service
            .settings(tournament_id)
            .await
            .ok()
            .flatten()
            .ok_or(TestSendError::NoWebhook)?;
        let revision = settings.webhook_revision;
        let url = settings
            .discord_webhook_url
            .ok_or(TestSendError::NoWebhook)?;
        let now = Instant::now();
        // Check and stamp under the entry lock, so two racing requests
        // cannot both pass.
        match self.test_sent.entry(tournament_id) {
            dashmap::Entry::Occupied(mut last) => {
                let since = now.duration_since(*last.get());
                if since < TEST_COOLDOWN {
                    return Err(TestSendError::CoolingDown(TEST_COOLDOWN - since));
                }
                last.insert(now);
            }
            dashmap::Entry::Vacant(slot) => {
                slot.insert(now);
            }
        }
        let at = Utc::now();
        let outcome = self
            .client
            .execute(&url, &portal_discord::test_message(tournament_name), at)
            .await;
        observability::record_discord_response(&outcome);
        // A test that gets through also clears a broken mark on this URL.
        self.after_channel_send(tournament_id, revision, &outcome, at)
            .await;
        Ok(outcome)
    }

    /// Forget the tournament's test cooldown: a new webhook URL may be
    /// tested at once.
    pub fn reset_test_cooldown(&self, tournament_id: TournamentId) {
        self.test_sent.remove(&tournament_id);
    }

    // ------------------------------------------------------------------
    // Delivery worker
    // ------------------------------------------------------------------

    /// Run passes until nothing more is due at `now` (bounded). Every
    /// pass sees the same `now`: for tests, which move the clock
    /// themselves. The worker uses [`Self::drain_deliveries_live`].
    pub async fn drain_deliveries(&self, now: DateTime<Utc>) -> DeliveryPassSummary {
        self.drain_deliveries_with(|| now).await
    }

    /// Run passes until nothing more is due, reading the clock afresh for
    /// each pass.
    pub async fn drain_deliveries_live(&self) -> DeliveryPassSummary {
        self.drain_deliveries_with(Utc::now).await
    }

    async fn drain_deliveries_with(
        &self,
        clock: impl Fn() -> DateTime<Utc>,
    ) -> DeliveryPassSummary {
        let mut total = DeliveryPassSummary::default();
        for _ in 0..MAX_PASSES_PER_DRAIN {
            let pass = self.run_delivery_pass(clock()).await;
            total.add(pass);
            if pass.claimed == 0 {
                break;
            }
        }
        total
    }

    /// One pass: expire overdue posts, release stale claims, then send each
    /// channel's oldest due post. `now` decides what is due and expired
    /// (tests move it); claims and their staleness use the database's
    /// clock, so a test's clock can never back-date a lease.
    pub async fn run_delivery_pass(&self, now: DateTime<Utc>) -> DeliveryPassSummary {
        let mut summary = DeliveryPassSummary::default();
        if !self.config.enabled {
            summary.paused = true;
            return summary;
        }
        let repo = self.service.repo();
        match repo.expire_deliveries(now).await {
            Ok(kinds) => {
                for kind in &kinds {
                    observability::record_discord_delivery(kind, "expired");
                }
                if !kinds.is_empty() {
                    info!(
                        expired = kinds.len(),
                        "Discord posts dropped: not sent in time"
                    );
                }
                summary.expired = u32::try_from(kinds.len()).unwrap_or(u32::MAX);
            }
            Err(e) => error!(error = %e, "could not expire Discord deliveries"),
        }
        let stale_after = chrono::Duration::from_std(STALE_CLAIM).unwrap_or_default();
        match repo.release_stale_deliveries(stale_after).await {
            Ok(0) => {}
            Ok(n) => {
                warn!(
                    released = n,
                    "Discord deliveries left mid-send were queued again"
                );
                summary.released = u32::try_from(n).unwrap_or(u32::MAX);
            }
            Err(e) => error!(error = %e, "could not release stale Discord deliveries"),
        }
        let claimed = match repo.claim_deliveries(now, BATCH).await {
            Ok(rows) => rows,
            Err(e) => {
                error!(error = %e, "could not claim Discord deliveries");
                return summary;
            }
        };
        summary.claimed = u32::try_from(claimed.len()).unwrap_or(u32::MAX);
        // One row per channel, so these can go side by side.
        let results = join_all(claimed.into_iter().map(|d| self.deliver(d, now))).await;
        for r in results {
            summary.add(r);
        }
        if let Ok(stats) = repo.outbox_stats().await {
            observability::record_discord_outbox(stats.pending, stats.oldest_pending_at, now);
        }
        summary
    }

    /// Send one claimed delivery and record how it went.
    async fn deliver(&self, d: NotificationDelivery, now: DateTime<Utc>) -> DeliveryPassSummary {
        let mut summary = DeliveryPassSummary::default();
        let result = match d.target_kind.parse::<DeliveryTargetKind>() {
            Ok(DeliveryTargetKind::TournamentChannel) => {
                self.deliver_to_channel(&d, now, &mut summary).await
            }
            Err(e) => DeliveryResult::Finished {
                status: DeliveryStatus::Failed,
                error: e,
            },
        };
        let outcome = match &result {
            DeliveryResult::Sent { .. } => {
                summary.sent += 1;
                let latency = (now - d.created_at).to_std().unwrap_or_default();
                observability::record_discord_delivery_latency(&d.target_kind, latency);
                "sent"
            }
            DeliveryResult::Retry { .. } => {
                summary.retried += 1;
                "retry"
            }
            DeliveryResult::Finished {
                status: DeliveryStatus::Skipped,
                ..
            } => {
                summary.skipped += 1;
                "skipped"
            }
            DeliveryResult::Finished {
                status: DeliveryStatus::Expired,
                ..
            } => {
                summary.expired += 1;
                "expired"
            }
            DeliveryResult::Finished { .. } => {
                summary.failed += 1;
                "failed"
            }
        };
        observability::record_discord_delivery(&d.kind, outcome);
        let Some(token) = d.claim_token else {
            error!(delivery_id = %d.id, "claimed Discord delivery has no lease");
            return summary;
        };
        match self
            .service
            .repo()
            .finish_delivery(d.id, token, &result)
            .await
        {
            Ok(true) => {}
            // The claim went stale and another pass took it over; its
            // outcome stands. (The post may have been sent twice.)
            Ok(false) => warn!(delivery_id = %d.id,
                "Discord delivery lease lost; this attempt's outcome was discarded"),
            // The claim goes stale and is released; at worst the post is
            // sent twice.
            Err(e) => {
                error!(delivery_id = %d.id, error = %e, "could not record a Discord delivery");
            }
        }
        summary
    }

    async fn deliver_to_channel(
        &self,
        d: &NotificationDelivery,
        now: DateTime<Utc>,
        summary: &mut DeliveryPassSummary,
    ) -> DeliveryResult {
        let tournament_id = TournamentId::from_uuid(d.target_id);
        let settings = match self.service.settings(tournament_id).await {
            Ok(s) => s,
            Err(e) => {
                return retry(d, now, format!("could not read the channel settings: {e}"));
            }
        };
        let skip = |why: &str| DeliveryResult::Finished {
            status: DeliveryStatus::Skipped,
            error: why.to_string(),
        };
        let Some(settings) = settings else {
            return skip("the channel was removed");
        };
        if !settings.discord_enabled {
            return skip("posting was switched off");
        }
        if settings.webhook_broken_at.is_some() {
            // Claimed just as the webhook was marked broken: wait for a new
            // URL like the rest of the channel's posts.
            return DeliveryResult::Retry {
                next_attempt_at: now + PARKED_RETRY,
                error: "the webhook is broken; waiting for a new URL".to_string(),
                counts_as_attempt: false,
            };
        }
        let Some(url) = settings.discord_webhook_url else {
            return if settings.webhook_unreadable {
                DeliveryResult::Retry {
                    next_attempt_at: now + PARKED_RETRY,
                    error: "the stored webhook cannot be decrypted (PORTAL_SECRETS_KEY)"
                        .to_string(),
                    counts_as_attempt: false,
                }
            } else {
                skip("the webhook was removed")
            };
        };
        let payload = match serde_json::from_value::<ChannelPostPayload>(d.payload.clone()) {
            Ok(p) => p,
            Err(e) => {
                return DeliveryResult::Finished {
                    status: DeliveryStatus::Failed,
                    error: format!("unreadable payload: {e}"),
                };
            }
        };
        let body = channel_message(
            &ChannelPost {
                tournament_name: &payload.tournament_name,
                title: &payload.title,
                body: &payload.body,
                link: &payload.link,
            },
            self.public_url.as_deref(),
        );
        let revision = settings.webhook_revision;
        let outcome = self.client.execute(&url, &body, now).await;
        observability::record_discord_response(&outcome);
        if self
            .after_channel_send(tournament_id, revision, &outcome, now)
            .await
        {
            summary.webhooks_broken += 1;
        }
        let detail = outcome.describe();
        match outcome {
            SendOutcome::Sent { message_id } => {
                info!(%tournament_id, delivery_id = %d.id, kind = %d.kind,
                    "Discord notification posted");
                DeliveryResult::Sent {
                    at: now,
                    discord_message_id: message_id,
                }
            }
            SendOutcome::Deferred { until, scope } => {
                observability::record_discord_rate_limited(scope.as_str());
                DeliveryResult::Retry {
                    next_attempt_at: until,
                    error: detail,
                    counts_as_attempt: false,
                }
            }
            SendOutcome::RateLimited { retry_after, scope } => {
                observability::record_discord_rate_limited(scope.as_str());
                // Circuit breaker: a channel that keeps getting 429s (each
                // counts towards Discord's invalid-request ban) backs off
                // for minutes, whatever retry_after said.
                let streak = settings.consecutive_rate_limits + 1;
                let wait = if streak >= RATE_LIMIT_BREAKER_THRESHOLD {
                    retry_after.max(rate_limit_breaker_wait())
                } else {
                    retry_after
                };
                warn!(%tournament_id, delivery_id = %d.id, scope = scope.as_str(),
                    retry_after_ms = retry_after.num_milliseconds(), streak,
                    wait_ms = wait.num_milliseconds(), "Discord rate-limited a post");
                DeliveryResult::Retry {
                    next_attempt_at: now + wait,
                    error: detail,
                    counts_as_attempt: false,
                }
            }
            SendOutcome::Transient { .. } => {
                warn!(%tournament_id, delivery_id = %d.id, attempt = d.attempts + 1, %detail,
                    "Discord notification not delivered; will retry");
                retry(d, now, detail)
            }
            SendOutcome::WebhookGone { .. } => {
                warn!(%tournament_id, delivery_id = %d.id, %detail,
                    "Discord webhook is gone; posting to it stops until a new URL is saved");
                DeliveryResult::Finished {
                    status: DeliveryStatus::Failed,
                    error: detail,
                }
            }
            SendOutcome::Rejected { .. } => {
                warn!(%tournament_id, delivery_id = %d.id, %detail,
                    "Discord refused a notification");
                DeliveryResult::Finished {
                    status: DeliveryStatus::Failed,
                    error: detail,
                }
            }
        }
    }

    /// Record a send to a tournament's channel on its settings (health for
    /// the admin card) and mark a gone webhook broken. Returns whether it
    /// was marked broken.
    async fn after_channel_send(
        &self,
        tournament_id: TournamentId,
        revision: i32,
        outcome: &SendOutcome,
        at: DateTime<Utc>,
    ) -> bool {
        let repo = self.service.repo();
        let detail = outcome.describe();
        let (health, broken) = match outcome {
            SendOutcome::Sent { .. } => (ChannelOutcome::Delivered, None),
            // Nothing was sent; not a failure of the channel.
            SendOutcome::Deferred { .. } => return false,
            SendOutcome::RateLimited { .. } => (ChannelOutcome::RateLimited(&detail), None),
            SendOutcome::WebhookGone { status: 404 } => (
                ChannelOutcome::Failed(&detail),
                Some(BROKEN_WEBHOOK_DELETED),
            ),
            SendOutcome::WebhookGone { .. } => (
                ChannelOutcome::Failed(&detail),
                Some(BROKEN_WEBHOOK_UNAUTHORIZED),
            ),
            _ => (ChannelOutcome::Failed(&detail), None),
        };
        if let Err(e) = repo
            .record_channel_outcome(tournament_id, revision, at, health)
            .await
        {
            warn!(%tournament_id, error = %e, "could not record Discord delivery health");
        }
        let Some(reason) = broken else {
            return false;
        };
        // Only the URL revision that answered 404/401 is marked: an
        // organiser may have pasted a new one meanwhile.
        if let Err(e) = repo
            .mark_webhook_broken(tournament_id, revision, reason, at)
            .await
        {
            error!(%tournament_id, error = %e, "could not mark a Discord webhook broken");
            return false;
        }
        true
    }
}

/// The delay before retry number `attempt` (1-based): exponential from
/// [`BASE_BACKOFF`], capped at [`MAX_BACKOFF`], ±20% jitter.
#[must_use]
pub fn backoff(attempt: i32) -> Duration {
    let exp = u32::try_from(attempt.saturating_sub(1).clamp(0, 16)).unwrap_or(16);
    let base = BASE_BACKOFF
        .saturating_mul(2u32.saturating_pow(exp))
        .min(MAX_BACKOFF);
    base.mul_f64(rand::rng().random_range(0.8..=1.2))
}

/// Retry a failed attempt later, or give up after [`MAX_ATTEMPTS`].
fn retry(d: &NotificationDelivery, now: DateTime<Utc>, error: String) -> DeliveryResult {
    let attempt = d.attempts + 1;
    if attempt >= MAX_ATTEMPTS {
        return DeliveryResult::Finished {
            status: DeliveryStatus::Failed,
            error: format!("gave up after {attempt} attempts: {error}"),
        };
    }
    DeliveryResult::Retry {
        next_attempt_at: now + chrono::Duration::from_std(backoff(attempt)).unwrap_or_default(),
        error,
        counts_as_attempt: true,
    }
}

/// Spawn the delivery worker: encrypts any plaintext webhook URLs (when
/// `PORTAL_SECRETS_KEY` is set), then drains the outbox whenever something
/// is queued and every [`POLL_INTERVAL`].
pub fn spawn_delivery_task(state: AppState, shutdown: Arc<Notify>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let notifier = state.notifier.clone();
        let repo = notifier.service.repo();
        if repo.encrypts() {
            match repo.encrypt_stored_webhooks().await {
                Ok(0) => {}
                Ok(n) => info!(encrypted = n, "Discord webhook URLs encrypted at rest"),
                Err(e) => error!(error = %e, "could not encrypt stored Discord webhook URLs"),
            }
        } else {
            warn!("PORTAL_SECRETS_KEY is not set: Discord webhook URLs are stored in plaintext");
        }
        if !notifier.delivery_enabled() {
            warn!("DISCORD_DELIVERY_ENABLED is off: Discord posts are queued but not sent");
        }
        info!("Discord delivery task started");
        let mut tick = tokio::time::interval(POLL_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Registered once, so a shutdown signalled mid-drain is not missed
        // (`notify_waiters` only reaches registered waiters).
        let stop = shutdown.notified();
        tokio::pin!(stop);
        stop.as_mut().enable();
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                () = notifier.wake.notified() => {}
                () = &mut stop => {
                    info!("Discord delivery task shutting down");
                    return;
                }
            }
            let summary = notifier.drain_deliveries_live().await;
            if summary.claimed > 0 || summary.expired > 0 || summary.released > 0 {
                info!(?summary, "Discord delivery pass");
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{BASE_BACKOFF, MAX_BACKOFF, backoff};

    #[test]
    fn backoff_doubles_with_jitter_and_caps() {
        for _ in 0..50 {
            let first = backoff(1);
            assert!(first >= BASE_BACKOFF.mul_f64(0.8) && first <= BASE_BACKOFF.mul_f64(1.2));
            let third = backoff(3);
            assert!(third >= BASE_BACKOFF.mul_f64(3.2) && third <= BASE_BACKOFF.mul_f64(4.8));
            assert!(backoff(30) <= MAX_BACKOFF.mul_f64(1.2));
            assert!(backoff(0) <= BASE_BACKOFF.mul_f64(1.2));
        }
    }
}
