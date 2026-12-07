//! Notifications: short messages to one user about something in a match that
//! asks for their attention or that they will want to know.

use chrono::{DateTime, Utc};
use portal_core::{
    NotificationDeliveryId, NotificationId, TournamentId, TournamentMatchId,
    TournamentRegistrationId, UserId,
};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// What a notification is about. The wire value is the snake_case name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    ProposalReceived,
    ProposalAccepted,
    ProposalRejected,
    ProposalExpired,
    MatchTimeSet,
    CheckinOpen,
    CheckinReminder,
    VetoStarted,
    ServerReady,
    ServerQueued,
    ServerAssignedFromQueue,
    ResultToConfirm,
    ResultFinal,
    DisputeRuled,
    MatchReset,
    /// A map of the match went live on the game server. Channel only.
    MatchLive,
    /// A map finished. Channel only.
    MapResult,
    /// The game server reported the end of the series. Channel only.
    MatchFinished,
    SubstitutionAdded,
    SubstitutionFailed,
}

impl NotificationKind {
    /// Every kind, in a stable order.
    pub const ALL: [Self; 20] = [
        Self::ProposalReceived,
        Self::ProposalAccepted,
        Self::ProposalRejected,
        Self::ProposalExpired,
        Self::MatchTimeSet,
        Self::CheckinOpen,
        Self::CheckinReminder,
        Self::VetoStarted,
        Self::ServerReady,
        Self::ServerQueued,
        Self::ServerAssignedFromQueue,
        Self::ResultToConfirm,
        Self::ResultFinal,
        Self::DisputeRuled,
        Self::MatchReset,
        Self::MatchLive,
        Self::MapResult,
        Self::MatchFinished,
        Self::SubstitutionAdded,
        Self::SubstitutionFailed,
    ];

    /// The stored and serialised name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProposalReceived => "proposal_received",
            Self::ProposalAccepted => "proposal_accepted",
            Self::ProposalRejected => "proposal_rejected",
            Self::ProposalExpired => "proposal_expired",
            Self::MatchTimeSet => "match_time_set",
            Self::CheckinOpen => "checkin_open",
            Self::CheckinReminder => "checkin_reminder",
            Self::VetoStarted => "veto_started",
            Self::ServerReady => "server_ready",
            Self::ServerQueued => "server_queued",
            Self::ServerAssignedFromQueue => "server_assigned_from_queue",
            Self::ResultToConfirm => "result_to_confirm",
            Self::ResultFinal => "result_final",
            Self::DisputeRuled => "dispute_ruled",
            Self::MatchReset => "match_reset",
            Self::MatchLive => "match_live",
            Self::MapResult => "map_result",
            Self::MatchFinished => "match_finished",
            Self::SubstitutionAdded => "substitution_added",
            Self::SubstitutionFailed => "substitution_failed",
        }
    }

    /// Whether the event is also posted to the tournament's Discord channel
    /// (when one is configured): the things a whole team wants to see.
    #[must_use]
    pub const fn goes_to_discord(self) -> bool {
        matches!(
            self,
            Self::ProposalReceived
                | Self::ProposalAccepted
                | Self::MatchTimeSet
                | Self::CheckinOpen
                | Self::CheckinReminder
                | Self::ServerReady
                | Self::ServerAssignedFromQueue
                | Self::ResultFinal
                | Self::MatchLive
                | Self::MapResult
                | Self::MatchFinished
        )
    }

    /// How long a channel post of this kind is worth sending. Past it the
    /// post is dropped (`expired`): "check-in is open" an hour after
    /// check-in closed is noise.
    #[must_use]
    pub fn channel_ttl(self) -> chrono::Duration {
        match self {
            Self::CheckinOpen | Self::CheckinReminder => chrono::Duration::minutes(30),
            Self::ServerReady | Self::ServerAssignedFromQueue | Self::ServerQueued => {
                chrono::Duration::hours(1)
            }
            Self::MatchLive | Self::VetoStarted => chrono::Duration::hours(2),
            Self::MapResult | Self::MatchFinished | Self::ResultFinal | Self::ResultToConfirm => {
                chrono::Duration::hours(12)
            }
            _ => chrono::Duration::hours(24),
        }
    }

    /// Whether the event is only for the tournament's channel: play-by-play
    /// that the players, who are in the game, need no notification about.
    #[must_use]
    pub const fn channel_only(self) -> bool {
        matches!(
            self,
            Self::MatchLive | Self::MapResult | Self::MatchFinished
        )
    }
}

impl fmt::Display for NotificationKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for NotificationKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|k| k.as_str() == s)
            .ok_or_else(|| format!("unknown notification kind: {s}"))
    }
}

/// A stored notification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Notification {
    pub id: NotificationId,
    pub user_id: UserId,
    /// Kept as text so a row written by a newer build still lists.
    pub kind: String,
    pub title: String,
    pub body: String,
    /// SPA path to open.
    pub link: Option<String>,
    pub tournament_id: Option<TournamentId>,
    pub match_id: Option<TournamentMatchId>,
    pub created_at: DateTime<Utc>,
    pub read_at: Option<DateTime<Utc>>,
}

/// One notification to write for each recipient.
#[derive(Debug, Clone)]
pub struct NewNotification {
    pub kind: NotificationKind,
    pub title: String,
    pub body: String,
    pub link: Option<String>,
    pub tournament_id: Option<TournamentId>,
    pub match_id: Option<TournamentMatchId>,
    /// A recipient gets at most one notification per key.
    pub dedupe_key: Option<String>,
}

/// Who among a registration's people a notification is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audience {
    /// Everyone on the active roster (or the registered player).
    Roster,
    /// Those who can act for the registration: the registered player, or the
    /// team's captain, owner and active delegates.
    Schedulers,
}

/// What a notification needs to know about the match it is about.
#[derive(Debug, Clone)]
pub struct MatchNotificationContext {
    pub match_id: TournamentMatchId,
    pub tournament_id: TournamentId,
    pub tournament_name: String,
    pub tournament_slug: String,
    pub round: i32,
    pub participant1_registration_id: Option<TournamentRegistrationId>,
    pub participant1_name: Option<String>,
    pub participant2_registration_id: Option<TournamentRegistrationId>,
    pub participant2_name: Option<String>,
    pub participant1_score: Option<i32>,
    pub participant2_score: Option<i32>,
    pub winner_registration_id: Option<TournamentRegistrationId>,
    /// The match status as stored (`completed`, `forfeit`, …).
    pub status: String,
    /// The match's most recent game-server reservation. The confirmed
    /// result's channel key includes it, so it matches the key of the
    /// `MatchFinished` the series' (latest) reservation reported, and a reset
    /// match replayed on a new server is announced again.
    pub latest_reservation_id: Option<uuid::Uuid>,
}

impl MatchNotificationContext {
    /// The latest reservation as a key part (`-` when none).
    #[must_use]
    pub fn play_key(&self) -> String {
        self.latest_reservation_id
            .map_or_else(|| "-".to_string(), |r| r.to_string())
    }
}

impl MatchNotificationContext {
    /// "A vs B".
    #[must_use]
    pub fn fixture(&self) -> String {
        format!(
            "{} vs {}",
            self.participant1_name.as_deref().unwrap_or("TBD"),
            self.participant2_name.as_deref().unwrap_or("TBD")
        )
    }

    /// The name of a participant, or "a team".
    #[must_use]
    pub fn name_of(&self, registration_id: TournamentRegistrationId) -> String {
        if Some(registration_id) == self.participant1_registration_id {
            self.participant1_name
                .clone()
                .unwrap_or_else(|| "A team".to_string())
        } else if Some(registration_id) == self.participant2_registration_id {
            self.participant2_name
                .clone()
                .unwrap_or_else(|| "A team".to_string())
        } else {
            "A team".to_string()
        }
    }

    /// The other participant of the match.
    #[must_use]
    pub fn opponent_of(
        &self,
        registration_id: TournamentRegistrationId,
    ) -> Option<TournamentRegistrationId> {
        if Some(registration_id) == self.participant1_registration_id {
            self.participant2_registration_id
        } else if Some(registration_id) == self.participant2_registration_id {
            self.participant1_registration_id
        } else {
            None
        }
    }

    /// Both participants that are set.
    #[must_use]
    pub fn participants(&self) -> Vec<TournamentRegistrationId> {
        [
            self.participant1_registration_id,
            self.participant2_registration_id,
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// SPA path of the match page.
    #[must_use]
    pub fn link(&self) -> String {
        format!(
            "/tournaments/{}/matches/{}",
            self.tournament_slug, self.match_id
        )
    }
}

/// Admin-only delivery settings of a tournament.
#[derive(Debug, Clone)]
pub struct TournamentNotificationSettings {
    pub tournament_id: TournamentId,
    /// The webhook URL, decrypted. `None` when there is none, or when it is
    /// stored encrypted and cannot be decrypted ([`Self::webhook_unreadable`]).
    pub discord_webhook_url: Option<String>,
    /// A webhook is stored encrypted, but the server's `PORTAL_SECRETS_KEY`
    /// is missing or different: it must be pasted again.
    pub webhook_unreadable: bool,
    pub discord_enabled: bool,
    pub updated_at: DateTime<Utc>,
    pub updated_by: Option<UserId>,
    /// Set when Discord said the webhook is gone (401/403/404); nothing is
    /// sent to it until a new URL is saved.
    pub webhook_broken_at: Option<DateTime<Utc>>,
    /// Why: [`BROKEN_WEBHOOK_DELETED`] or [`BROKEN_WEBHOOK_UNAUTHORIZED`].
    pub webhook_broken_reason: Option<String>,
    pub last_delivered_at: Option<DateTime<Utc>>,
    pub last_failed_at: Option<DateTime<Utc>>,
    /// The last failure, without the URL.
    pub last_error: Option<String>,
    /// Bumped each time the URL is saved; ties a broken mark to the URL that
    /// was sent to.
    pub webhook_revision: i32,
    /// 429s in a row from the channel's webhook.
    pub consecutive_rate_limits: i32,
}

/// After this many 429s in a row a channel backs off for
/// [`RATE_LIMIT_BREAKER_WAIT`] and the admin card says it is rate-limited.
pub const RATE_LIMIT_BREAKER_THRESHOLD: i32 = 5;

/// How long a channel past [`RATE_LIMIT_BREAKER_THRESHOLD`] waits.
#[must_use]
pub fn rate_limit_breaker_wait() -> chrono::Duration {
    chrono::Duration::minutes(10)
}

/// How a send to a tournament's channel went, for its health record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelOutcome<'a> {
    /// Discord took it: clears the error streaks (and a broken mark on the
    /// same webhook revision).
    Delivered,
    /// Discord answered 429.
    RateLimited(&'a str),
    /// Any other failure.
    Failed(&'a str),
}

impl TournamentNotificationSettings {
    /// Whether a webhook is stored, readable or not.
    #[must_use]
    pub const fn has_webhook(&self) -> bool {
        self.discord_webhook_url.is_some() || self.webhook_unreadable
    }
}

/// Discord answered 404: the webhook was deleted.
pub const BROKEN_WEBHOOK_DELETED: &str = "webhook_deleted";
/// Discord answered 401/403: the webhook's token is no longer valid.
pub const BROKEN_WEBHOOK_UNAUTHORIZED: &str = "webhook_unauthorized";

/// Where a delivery goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeliveryTargetKind {
    /// A tournament's Discord channel webhook; the target id is the
    /// tournament's.
    TournamentChannel,
}

impl DeliveryTargetKind {
    /// The stored name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TournamentChannel => "tournament_channel",
        }
    }
}

impl FromStr for DeliveryTargetKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "tournament_channel" => Ok(Self::TournamentChannel),
            other => Err(format!("unknown delivery target: {other}")),
        }
    }
}

/// Where a delivery is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    /// Waiting to be sent (first time, or again after a failure).
    Pending,
    /// Claimed by the worker and being sent.
    Sending,
    Sent,
    /// Given up: Discord refused it, or it failed too often.
    Failed,
    /// Not sent in time to be worth sending.
    Expired,
    /// Not sent because the channel was switched off or removed.
    Skipped,
}

impl DeliveryStatus {
    /// Every status.
    pub const ALL: [Self; 6] = [
        Self::Pending,
        Self::Sending,
        Self::Sent,
        Self::Failed,
        Self::Expired,
        Self::Skipped,
    ];

    /// The stored name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Sending => "sending",
            Self::Sent => "sent",
            Self::Failed => "failed",
            Self::Expired => "expired",
            Self::Skipped => "skipped",
        }
    }

    /// Whether an organiser may send it again.
    #[must_use]
    pub const fn retryable(self) -> bool {
        matches!(self, Self::Failed | Self::Expired | Self::Skipped)
    }
}

impl FromStr for DeliveryStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|k| k.as_str() == s)
            .ok_or_else(|| format!("unknown delivery status: {s}"))
    }
}

/// What a tournament channel post says. Stored as the delivery's payload
/// and rendered when it is sent, so the rendering can change without a
/// migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelPostPayload {
    pub tournament_name: String,
    pub title: String,
    pub body: String,
    /// SPA path of the match page.
    pub link: String,
}

/// A delivery to queue.
#[derive(Debug, Clone)]
pub struct NewDelivery {
    pub target_kind: DeliveryTargetKind,
    pub target_id: uuid::Uuid,
    pub kind: NotificationKind,
    pub payload: serde_json::Value,
    /// The target receives each key once.
    pub dedupe_key: String,
    pub expires_at: DateTime<Utc>,
}

/// A queued (or finished) delivery.
#[derive(Debug, Clone)]
pub struct NotificationDelivery {
    pub id: NotificationDeliveryId,
    pub target_kind: String,
    pub target_id: uuid::Uuid,
    /// Kept as text, like [`Notification::kind`].
    pub kind: String,
    pub payload: serde_json::Value,
    pub dedupe_key: String,
    pub status: DeliveryStatus,
    /// Failed attempts so far (a rate-limit wait is not one).
    pub attempts: i32,
    pub next_attempt_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub claimed_at: Option<DateTime<Utc>>,
    /// The current claim's lease (see `finish_delivery`).
    pub claim_token: Option<uuid::Uuid>,
    pub sent_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub discord_message_id: Option<i64>,
    pub created_at: DateTime<Utc>,
}

/// How a send attempt ended, for the outbox row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryResult {
    Sent {
        at: DateTime<Utc>,
        discord_message_id: Option<i64>,
    },
    /// Back to `pending`, to be tried at `next_attempt_at`.
    Retry {
        next_attempt_at: DateTime<Utc>,
        error: String,
        /// False for a wait that is not the target's fault (rate limit).
        counts_as_attempt: bool,
    },
    /// Done without sending: `Failed`, `Expired` or `Skipped`.
    Finished {
        status: DeliveryStatus,
        error: String,
    },
}

/// The outbox at a glance, for metrics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OutboxStats {
    pub pending: i64,
    pub oldest_pending_at: Option<DateTime<Utc>>,
}

/// A registration whose side has not checked in and whose window closes soon.
#[derive(Debug, Clone)]
pub struct CheckInReminderCandidate {
    pub match_id: TournamentMatchId,
    pub registration_id: TournamentRegistrationId,
    pub deadline: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::NotificationKind;

    #[test]
    fn kind_names_round_trip() {
        for kind in NotificationKind::ALL {
            assert_eq!(kind.as_str().parse::<NotificationKind>(), Ok(kind));
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                serde_json::Value::String(kind.as_str().to_string())
            );
        }
    }
}
