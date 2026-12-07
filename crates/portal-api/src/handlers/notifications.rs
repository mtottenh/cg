//! Notification endpoints: a user's own notifications, and an organiser's
//! Discord delivery settings for a tournament.

use crate::dto::common::DataResponse;
use crate::error::{ApiError, ApiResult};
use crate::extractors::{AuthenticatedUser, PermissionChecker};
use crate::state::AppState;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use chrono::{DateTime, Utc};
use portal_core::{NotificationDeliveryId, NotificationId, TournamentId};
use portal_domain::entities::notification::{
    ChannelPostPayload, DeliveryStatus, Notification, NotificationDelivery,
    TournamentNotificationSettings,
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

fn request_id(headers: &HeaderMap) -> &str {
    headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown")
}

/// One notification.
#[derive(Debug, Serialize, ToSchema)]
pub struct NotificationResponse {
    pub id: String,
    /// What it is about, e.g. `proposal_received`, `checkin_open`,
    /// `server_ready`.
    pub kind: String,
    pub title: String,
    pub body: String,
    /// SPA path to open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tournament_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub match_id: Option<String>,
    pub created_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_at: Option<DateTime<Utc>>,
}

impl From<Notification> for NotificationResponse {
    fn from(n: Notification) -> Self {
        Self {
            id: n.id.to_string(),
            kind: n.kind,
            title: n.title,
            body: n.body,
            link: n.link,
            tournament_id: n.tournament_id.map(|t| t.to_string()),
            match_id: n.match_id.map(|m| m.to_string()),
            created_at: n.created_at,
            read_at: n.read_at,
        }
    }
}

/// A page of the caller's notifications, newest first.
#[derive(Debug, Serialize, ToSchema)]
pub struct NotificationListResponse {
    pub items: Vec<NotificationResponse>,
    pub unread_count: i64,
    pub has_more: bool,
}

/// Unread count, and the newest unread notification.
#[derive(Debug, Serialize, ToSchema)]
pub struct NotificationUnreadCountResponse {
    pub unread_count: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_id: Option<String>,
}

/// Query for listing notifications.
#[derive(Debug, Deserialize, IntoParams)]
pub struct NotificationListQuery {
    /// Only unread notifications.
    #[serde(default)]
    pub unread_only: bool,
    /// Page size, at most 100 (default 30).
    pub limit: Option<i64>,
    /// Return notifications older than this one.
    pub before: Option<String>,
}

/// Which notifications to mark read: `ids`, or `all`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct MarkNotificationsReadRequest {
    /// At most 100 ids.
    pub ids: Option<Vec<String>>,
    pub all: Option<bool>,
}

/// How many notifications were marked read.
#[derive(Debug, Serialize, ToSchema)]
pub struct MarkNotificationsReadResponse {
    pub updated: u64,
}

/// A tournament's Discord delivery settings. The webhook URL itself is never
/// returned: it lets anyone post to the channel.
#[derive(Debug, Serialize, ToSchema)]
pub struct NotificationSettingsResponse {
    pub discord_enabled: bool,
    /// A webhook is stored (it may still be broken or unreadable; see
    /// `delivery`).
    pub discord_webhook_configured: bool,
    /// The last 6 characters of the stored webhook URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discord_webhook_hint: Option<String>,
    /// How delivery to the channel is going, for the settings card.
    pub delivery: DiscordDeliveryHealth,
}

/// The state of a tournament channel's delivery, most urgent first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DiscordDeliveryState {
    /// The server's `DISCORD_DELIVERY_ENABLED` is off: nothing is sent to
    /// any channel. Posts queue and expire.
    Paused,
    /// A webhook is stored encrypted but the server cannot decrypt it (its
    /// `PORTAL_SECRETS_KEY` changed): paste the webhook again.
    Unreadable,
    /// Discord said the webhook is gone (`broken_reason`); nothing is sent
    /// until a new URL is saved.
    Broken,
    /// No webhook stored.
    NotConfigured,
    /// A webhook is stored but posting is switched off.
    Off,
    /// Discord keeps answering 429 (`consecutive_rate_limits` in a row);
    /// the channel is backing off for minutes at a time.
    RateLimited,
    /// The most recent send failed (`last_error`); it is being retried.
    Failing,
    /// Configured and on, nothing sent yet.
    Idle,
    /// The most recent send succeeded.
    Healthy,
}

/// Delivery health of a tournament's Discord channel. Errors never contain
/// the webhook URL.
#[derive(Debug, Serialize, ToSchema)]
pub struct DiscordDeliveryHealth {
    /// Summary for the card; the fields below say why.
    pub state: DiscordDeliveryState,
    /// Discord answered 401/403/404 for the webhook; posting to it stopped.
    pub webhook_broken: bool,
    /// `webhook_deleted` (404) or `webhook_unauthorized` (401/403).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broken_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broken_at: Option<DateTime<Utc>>,
    /// A stored webhook cannot be decrypted with the server's key.
    pub webhook_unreadable: bool,
    /// The server-wide kill switch (`DISCORD_DELIVERY_ENABLED`) is off.
    pub delivery_paused: bool,
    /// Last post (or test message) Discord accepted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_delivered_at: Option<DateTime<Utc>>,
    /// Last post (or test message) that failed, and why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_failed_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Posts waiting to be sent (queued, retrying or held by a rate limit).
    pub pending_count: i64,
    /// 429s in a row from this webhook (0 after any success).
    pub consecutive_rate_limits: i32,
}

impl NotificationSettingsResponse {
    fn new(s: Option<&TournamentNotificationSettings>, pending_count: i64, paused: bool) -> Self {
        let url = s.and_then(|s| s.discord_webhook_url.as_deref());
        let configured = s.is_some_and(TournamentNotificationSettings::has_webhook);
        let enabled = s.is_some_and(|s| s.discord_enabled);
        let unreadable = s.is_some_and(|s| s.webhook_unreadable);
        let broken_at = s.and_then(|s| s.webhook_broken_at);
        let last_delivered_at = s.and_then(|s| s.last_delivered_at);
        let last_failed_at = s.and_then(|s| s.last_failed_at);
        let state = if paused {
            DiscordDeliveryState::Paused
        } else if unreadable {
            DiscordDeliveryState::Unreadable
        } else if broken_at.is_some() {
            DiscordDeliveryState::Broken
        } else if !configured {
            DiscordDeliveryState::NotConfigured
        } else if !enabled {
            DiscordDeliveryState::Off
        } else if s.is_some_and(|s| {
            s.consecutive_rate_limits
                >= portal_domain::entities::notification::RATE_LIMIT_BREAKER_THRESHOLD
        }) {
            DiscordDeliveryState::RateLimited
        } else {
            match (last_delivered_at, last_failed_at) {
                (_, Some(f)) if last_delivered_at.is_none_or(|d| f > d) => {
                    DiscordDeliveryState::Failing
                }
                (Some(_), _) => DiscordDeliveryState::Healthy,
                _ => DiscordDeliveryState::Idle,
            }
        };
        Self {
            discord_enabled: enabled,
            discord_webhook_configured: configured,
            discord_webhook_hint: url.map(|u| {
                let chars: Vec<char> = u.chars().collect();
                chars[chars.len().saturating_sub(6)..].iter().collect()
            }),
            delivery: DiscordDeliveryHealth {
                state,
                webhook_broken: broken_at.is_some(),
                broken_reason: s.and_then(|s| s.webhook_broken_reason.clone()),
                broken_at,
                webhook_unreadable: unreadable,
                delivery_paused: paused,
                last_delivered_at,
                last_failed_at,
                last_error: s.and_then(|s| s.last_error.clone()),
                pending_count,
                consecutive_rate_limits: s.map_or(0, |s| s.consecutive_rate_limits),
            },
        }
    }
}

/// The settings response for a tournament, with its delivery health.
async fn settings_response(
    state: &AppState,
    tournament_id: TournamentId,
    settings: Option<&TournamentNotificationSettings>,
) -> Result<NotificationSettingsResponse, ApiError> {
    let pending = state
        .notifier
        .service
        .pending_channel_posts(tournament_id)
        .await?;
    Ok(NotificationSettingsResponse::new(
        settings,
        pending,
        !state.notifier.delivery_enabled(),
    ))
}

/// Update a tournament's Discord delivery settings.
#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateNotificationSettingsRequest {
    pub discord_enabled: bool,
    /// Omit to keep the stored URL; `null` or `""` to remove it.
    #[serde(default, deserialize_with = "double_option")]
    #[schema(value_type = Option<String>)]
    pub discord_webhook_url: Option<Option<String>>,
}

/// Distinguish an absent field (`None`) from an explicit `null`
/// (`Some(None)`): the API contract gives the two different meanings (keep
/// the stored URL vs remove it).
#[allow(clippy::option_option)]
fn double_option<'de, D>(de: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(de).map(Some)
}

/// One post queued for (or sent to) the tournament's Discord channel.
#[derive(Debug, Serialize, ToSchema)]
pub struct NotificationDeliveryResponse {
    pub id: String,
    /// Notification kind, e.g. `match_live`, `server_ready`.
    pub kind: String,
    /// `pending`, `sending`, `sent`, `failed`, `expired` or `skipped`.
    pub status: String,
    /// The post's title, e.g. "Match live".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Failed attempts so far (rate-limit waits do not count).
    pub attempts: i32,
    pub created_at: DateTime<Utc>,
    /// When it will be (re)tried, while pending.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_attempt_at: Option<DateTime<Utc>>,
    /// Dropped if not sent by then.
    pub expires_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sent_at: Option<DateTime<Utc>>,
    /// Why the last attempt failed or why it was not sent. Never a URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Whether `POST …/retry` accepts it (failed, expired or skipped).
    pub retryable: bool,
}

impl From<NotificationDelivery> for NotificationDeliveryResponse {
    fn from(d: NotificationDelivery) -> Self {
        let title = serde_json::from_value::<ChannelPostPayload>(d.payload)
            .ok()
            .map(|p| p.title);
        Self {
            id: d.id.to_string(),
            kind: d.kind,
            status: d.status.as_str().to_string(),
            title,
            attempts: d.attempts,
            created_at: d.created_at,
            next_attempt_at: (d.status == DeliveryStatus::Pending).then_some(d.next_attempt_at),
            expires_at: d.expires_at,
            sent_at: d.sent_at,
            last_error: d.last_error,
            retryable: d.status.retryable(),
        }
    }
}

/// The tournament channel's recent deliveries, newest first.
#[derive(Debug, Serialize, ToSchema)]
pub struct NotificationDeliveryListResponse {
    pub items: Vec<NotificationDeliveryResponse>,
}

/// Query for listing deliveries.
#[derive(Debug, Deserialize, IntoParams)]
pub struct NotificationDeliveryListQuery {
    /// Only deliveries in this status (`pending`, `sending`, `sent`,
    /// `failed`, `expired`, `skipped`).
    pub status: Option<String>,
    /// At most 100 (default 25).
    pub limit: Option<i64>,
}

/// Whether a test message reached Discord.
#[derive(Debug, Serialize, ToSchema)]
pub struct NotificationTestResponse {
    pub delivered: bool,
    /// What went wrong (HTTP status or error), never the URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// List the caller's notifications.
#[utoipa::path(
    get,
    path = "/v1/me/notifications",
    params(NotificationListQuery),
    responses(
        (status = 200, description = "The caller's notifications, newest first", body = DataResponse<NotificationListResponse>),
        (status = 400, description = "Invalid cursor", body = ApiError),
        (status = 401, description = "Not logged in", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "notifications"
)]
pub async fn list_my_notifications(
    State(state): State<AppState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Query(q): Query<NotificationListQuery>,
) -> ApiResult<Json<DataResponse<NotificationListResponse>>> {
    let before: Option<NotificationId> = q
        .before
        .as_deref()
        .map(|b| {
            b.parse()
                .map_err(|_| ApiError::bad_request("Invalid notification ID format"))
        })
        .transpose()?;
    let page = state
        .notifier
        .service
        .list(auth.user_id, q.unread_only, q.limit.unwrap_or(30), before)
        .await?;
    Ok(Json(DataResponse::new(
        NotificationListResponse {
            items: page.items.into_iter().map(Into::into).collect(),
            unread_count: page.unread_count,
            has_more: page.has_more,
        },
        request_id(&headers),
    )))
}

/// The caller's unread notification count.
#[utoipa::path(
    get,
    path = "/v1/me/notifications/unread-count",
    responses(
        (status = 200, description = "Unread count and the newest unread id", body = DataResponse<NotificationUnreadCountResponse>),
        (status = 401, description = "Not logged in", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "notifications"
)]
pub async fn my_unread_count(
    State(state): State<AppState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
) -> ApiResult<Json<DataResponse<NotificationUnreadCountResponse>>> {
    let (unread_count, latest) = state.notifier.service.unread_count(auth.user_id).await?;
    Ok(Json(DataResponse::new(
        NotificationUnreadCountResponse {
            unread_count,
            latest_id: latest.map(|l| l.to_string()),
        },
        request_id(&headers),
    )))
}

/// Mark the caller's notifications read.
#[utoipa::path(
    post,
    path = "/v1/me/notifications/read",
    request_body = MarkNotificationsReadRequest,
    responses(
        (status = 200, description = "How many were marked read", body = DataResponse<MarkNotificationsReadResponse>),
        (status = 400, description = "Neither or both of `ids` and `all`, or more than 100 ids", body = ApiError),
        (status = 401, description = "Not logged in", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "notifications"
)]
pub async fn mark_my_notifications_read(
    State(state): State<AppState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Json(req): Json<MarkNotificationsReadRequest>,
) -> ApiResult<Json<DataResponse<MarkNotificationsReadResponse>>> {
    let all = req.all.unwrap_or(false);
    let updated = match (req.ids, all) {
        (Some(ids), false) => {
            if ids.is_empty() || ids.len() > 100 {
                return Err(ApiError::bad_request("Send between 1 and 100 ids"));
            }
            let ids = ids
                .iter()
                .map(|i| {
                    i.parse::<NotificationId>()
                        .map_err(|_| ApiError::bad_request("Invalid notification ID format"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            state
                .notifier
                .service
                .mark_read(auth.user_id, Some(&ids))
                .await?
        }
        (None, true) => state.notifier.service.mark_read(auth.user_id, None).await?,
        _ => {
            return Err(ApiError::bad_request(
                "Send either `ids` or `all: true`, not both",
            ));
        }
    };
    Ok(Json(DataResponse::new(
        MarkNotificationsReadResponse { updated },
        request_id(&headers),
    )))
}

fn parse_tournament_id(raw: &str) -> Result<TournamentId, ApiError> {
    raw.parse()
        .map_err(|_| ApiError::bad_request("Invalid tournament ID format"))
}

async fn require_settings_permission(
    state: &AppState,
    perm_checker: &PermissionChecker,
    auth: &AuthenticatedUser,
    tournament_id: TournamentId,
) -> Result<(), ApiError> {
    // 404 before 403, so an unknown id is not mistaken for a permission
    // problem.
    state
        .tournament_service
        .get_tournament(tournament_id)
        .await?;
    perm_checker
        .require_tournament_permission(
            auth,
            tournament_id.as_uuid(),
            portal_core::permissions::tournament::SETTINGS_MANAGE,
        )
        .await
}

/// Read a tournament's notification delivery settings.
#[utoipa::path(
    get,
    path = "/v1/admin/tournaments/{tournament_id}/notification-settings",
    params(("tournament_id" = String, Path, description = "Tournament ID")),
    responses(
        (status = 200, description = "Delivery settings (the webhook URL is never returned)", body = DataResponse<NotificationSettingsResponse>),
        (status = 403, description = "Forbidden", body = ApiError),
        (status = 404, description = "Tournament not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "notifications"
)]
pub async fn get_notification_settings(
    State(state): State<AppState>,
    auth: AuthenticatedUser,
    perm_checker: PermissionChecker,
    headers: HeaderMap,
    Path(tournament_id): Path<String>,
) -> ApiResult<Json<DataResponse<NotificationSettingsResponse>>> {
    let tournament_id = parse_tournament_id(&tournament_id)?;
    require_settings_permission(&state, &perm_checker, &auth, tournament_id).await?;
    let settings = state.notifier.service.settings(tournament_id).await?;
    let body = settings_response(&state, tournament_id, settings.as_ref()).await?;
    Ok(Json(DataResponse::new(body, request_id(&headers))))
}

/// Save a tournament's notification delivery settings.
#[utoipa::path(
    put,
    path = "/v1/admin/tournaments/{tournament_id}/notification-settings",
    params(("tournament_id" = String, Path, description = "Tournament ID")),
    request_body = UpdateNotificationSettingsRequest,
    responses(
        (status = 200, description = "Saved", body = DataResponse<NotificationSettingsResponse>),
        (status = 400, description = "Not a Discord webhook URL, or Discord turned on without one", body = ApiError),
        (status = 403, description = "Forbidden", body = ApiError),
        (status = 404, description = "Tournament not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "notifications"
)]
pub async fn update_notification_settings(
    State(state): State<AppState>,
    auth: AuthenticatedUser,
    perm_checker: PermissionChecker,
    headers: HeaderMap,
    Path(tournament_id): Path<String>,
    Json(req): Json<UpdateNotificationSettingsRequest>,
) -> ApiResult<Json<DataResponse<NotificationSettingsResponse>>> {
    let tournament_id = parse_tournament_id(&tournament_id)?;
    require_settings_permission(&state, &perm_checker, &auth, tournament_id).await?;
    let url_changed = req.discord_webhook_url.is_some();
    let saved = state
        .notifier
        .service
        .save_settings(
            tournament_id,
            req.discord_enabled,
            req.discord_webhook_url,
            auth.user_id,
        )
        .await?;
    if url_changed {
        // A new webhook may be tested straight away, and posts held back by
        // a broken one can go.
        state.notifier.reset_test_cooldown(tournament_id);
        state.notifier.wake_worker();
    }
    let body = settings_response(&state, tournament_id, Some(&saved)).await?;
    Ok(Json(DataResponse::new(body, request_id(&headers))))
}

/// Send a test message to the tournament's Discord webhook.
///
/// At most one test per tournament every 30 seconds (saving a new webhook
/// URL resets this). A webhook Discord reports deleted or revoked is marked
/// broken, exactly as when a post finds it so.
#[utoipa::path(
    post,
    path = "/v1/admin/tournaments/{tournament_id}/notification-settings/test",
    params(("tournament_id" = String, Path, description = "Tournament ID")),
    responses(
        (status = 200, description = "Whether Discord accepted the message", body = DataResponse<NotificationTestResponse>),
        (status = 400, description = "No usable webhook configured", body = ApiError),
        (status = 403, description = "Forbidden", body = ApiError),
        (status = 404, description = "Tournament not found", body = ApiError),
        (status = 429, description = "Tested less than 30 seconds ago; see Retry-After", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "notifications"
)]
pub async fn test_notification_settings(
    State(state): State<AppState>,
    auth: AuthenticatedUser,
    perm_checker: PermissionChecker,
    headers: HeaderMap,
    Path(tournament_id): Path<String>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse as _;
    let tournament_id = parse_tournament_id(&tournament_id)?;
    require_settings_permission(&state, &perm_checker, &auth, tournament_id).await?;
    let tournament = state
        .tournament_service
        .get_tournament(tournament_id)
        .await?;
    let outcome = match state
        .notifier
        .send_test(tournament_id, &tournament.name)
        .await
    {
        Ok(outcome) => outcome,
        Err(crate::notifications::TestSendError::NoWebhook) => {
            return Err(ApiError::bad_request("No Discord webhook is configured"));
        }
        Err(crate::notifications::TestSendError::CoolingDown(wait)) => {
            let secs = wait.as_secs().max(1);
            let mut response = ApiError::new(
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                "Too Many Requests",
                format!("A test message was sent recently; try again in {secs} seconds"),
            )
            .into_response();
            if let Ok(v) = axum::http::HeaderValue::from_str(&secs.to_string()) {
                response
                    .headers_mut()
                    .insert(axum::http::header::RETRY_AFTER, v);
            }
            return Ok(response);
        }
    };
    let body = match outcome {
        portal_discord::SendOutcome::Sent { .. } => NotificationTestResponse {
            delivered: true,
            detail: None,
        },
        other => NotificationTestResponse {
            delivered: false,
            detail: Some(other.describe()),
        },
    };
    Ok(Json(DataResponse::new(body, request_id(&headers))).into_response())
}

/// List the posts queued for and sent to the tournament's Discord channel.
#[utoipa::path(
    get,
    path = "/v1/admin/tournaments/{tournament_id}/notification-deliveries",
    params(
        ("tournament_id" = String, Path, description = "Tournament ID"),
        NotificationDeliveryListQuery,
    ),
    responses(
        (status = 200, description = "Recent deliveries, newest first (no webhook URLs)", body = DataResponse<NotificationDeliveryListResponse>),
        (status = 400, description = "Unknown status", body = ApiError),
        (status = 403, description = "Forbidden", body = ApiError),
        (status = 404, description = "Tournament not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "notifications"
)]
pub async fn list_notification_deliveries(
    State(state): State<AppState>,
    auth: AuthenticatedUser,
    perm_checker: PermissionChecker,
    headers: HeaderMap,
    Path(tournament_id): Path<String>,
    Query(q): Query<NotificationDeliveryListQuery>,
) -> ApiResult<Json<DataResponse<NotificationDeliveryListResponse>>> {
    let tournament_id = parse_tournament_id(&tournament_id)?;
    require_settings_permission(&state, &perm_checker, &auth, tournament_id).await?;
    let status = q
        .status
        .as_deref()
        .map(|s| {
            s.parse::<DeliveryStatus>()
                .map_err(|_| ApiError::bad_request(format!("Unknown delivery status: {s}")))
        })
        .transpose()?;
    let items = state
        .notifier
        .service
        .channel_deliveries(tournament_id, status, q.limit.unwrap_or(25))
        .await?;
    Ok(Json(DataResponse::new(
        NotificationDeliveryListResponse {
            items: items.into_iter().map(Into::into).collect(),
        },
        request_id(&headers),
    )))
}

/// Send a failed, expired or skipped channel post again, now.
#[utoipa::path(
    post,
    path = "/v1/admin/tournaments/{tournament_id}/notification-deliveries/{delivery_id}/retry",
    params(
        ("tournament_id" = String, Path, description = "Tournament ID"),
        ("delivery_id" = String, Path, description = "Delivery ID"),
    ),
    responses(
        (status = 200, description = "Queued again", body = DataResponse<NotificationDeliveryResponse>),
        (status = 403, description = "Forbidden", body = ApiError),
        (status = 404, description = "Tournament or delivery not found", body = ApiError),
        (status = 409, description = "The delivery is pending, being sent, or sent", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "notifications"
)]
pub async fn retry_notification_delivery(
    State(state): State<AppState>,
    auth: AuthenticatedUser,
    perm_checker: PermissionChecker,
    headers: HeaderMap,
    Path((tournament_id, delivery_id)): Path<(String, String)>,
) -> ApiResult<Json<DataResponse<NotificationDeliveryResponse>>> {
    let tournament_id = parse_tournament_id(&tournament_id)?;
    require_settings_permission(&state, &perm_checker, &auth, tournament_id).await?;
    let delivery_id: NotificationDeliveryId = delivery_id
        .parse()
        .map_err(|_| ApiError::bad_request("Invalid delivery ID format"))?;
    let delivery = state
        .notifier
        .service
        .retry_channel_delivery(tournament_id, delivery_id, Utc::now())
        .await?;
    state.notifier.wake_worker();
    Ok(Json(DataResponse::new(
        delivery.into(),
        request_id(&headers),
    )))
}
