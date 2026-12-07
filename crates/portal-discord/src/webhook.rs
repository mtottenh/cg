//! Discord webhook client: one `POST` per message, classified into what the
//! caller should do next.
//!
//! The webhook URL is a credential (anyone holding it can post to the
//! channel), so nothing here logs it or puts it in an error.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::RwLock;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Utc};

use crate::ratelimit::{LimitScope, RateLimitHeaders, RateLimiter, seconds};

/// How long one Discord request may take.
pub const DISCORD_TIMEOUT: StdDuration = StdDuration::from_secs(5);

/// What happened to one message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    /// Discord took it.
    Sent {
        /// The message's id, when Discord returned the message.
        message_id: Option<i64>,
    },
    /// Not sent: the rate limiter knows the bucket is empty until `until`.
    Deferred {
        /// When the limit lifts.
        until: DateTime<Utc>,
        /// Which limit.
        scope: LimitScope,
    },
    /// Discord answered 429; try again after `retry_after`.
    RateLimited {
        /// Discord's `retry_after`.
        retry_after: Duration,
        /// Route or global.
        scope: LimitScope,
    },
    /// A timeout, a connection failure or a 5xx: worth retrying.
    Transient {
        /// What went wrong, without the URL.
        detail: String,
    },
    /// 401, 403 or 404: the webhook was deleted or its token is wrong.
    /// Retrying cannot help and burns the invalid-request budget.
    WebhookGone {
        /// The HTTP status.
        status: u16,
    },
    /// Any other 4xx: Discord will not take this message.
    Rejected {
        /// The HTTP status.
        status: u16,
    },
}

impl SendOutcome {
    /// Metric label for the HTTP answer (`2xx`, `429`, `404`, `5xx`,
    /// `transport`, …), or `None` when nothing was sent.
    #[must_use]
    pub fn status_class(&self) -> Option<&'static str> {
        Some(match self {
            Self::Sent { .. } => "2xx",
            Self::Deferred { .. } => return None,
            Self::RateLimited { .. } => "429",
            Self::Transient { detail } if detail.contains("HTTP 5") => "5xx",
            Self::Transient { .. } => "transport",
            Self::WebhookGone { status: 401 } => "401",
            Self::WebhookGone { status: 403 } => "403",
            Self::WebhookGone { .. } => "404",
            Self::Rejected { .. } => "4xx",
        })
    }

    /// A short, URL-free description for logs, `last_error` and the admin.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Sent { .. } => "delivered".to_string(),
            Self::Deferred { .. } => "waiting for Discord's rate limit".to_string(),
            Self::RateLimited { .. } => "Discord rate-limited the webhook (HTTP 429)".to_string(),
            Self::Transient { detail } => detail.clone(),
            Self::WebhookGone { status: 404 } => {
                "Discord answered HTTP 404: the webhook was deleted".to_string()
            }
            Self::WebhookGone { status } => {
                format!("Discord answered HTTP {status}: the webhook token is no longer valid")
            }
            Self::Rejected { status } => format!("Discord answered HTTP {status}"),
        }
    }
}

/// Shortest wait after a 429 that did not come from Discord's API (no JSON
/// `retry_after`): typically a Cloudflare block of the whole IP, which lasts
/// far longer than a bucket reset. Treated as global.
pub const MIN_BODILESS_429_WAIT: StdDuration = StdDuration::from_secs(60);
/// Shortest wait after a global 429.
pub const MIN_GLOBAL_429_WAIT: StdDuration = StdDuration::from_secs(1);

/// How long to wait after a 429, and whether it holds everything.
fn rate_limit_wait(
    body_retry_after: Option<f64>,
    body_global: Option<bool>,
    header_retry_after: Option<f64>,
    headers: &RateLimitHeaders,
) -> (Duration, bool) {
    let floor = |d: Duration, min: StdDuration| d.max(Duration::from_std(min).unwrap_or_default());
    let Some(secs) = body_retry_after else {
        // Not Discord's API answering: hold everything, for a while.
        let hinted = seconds(header_retry_after.or(headers.reset_after).unwrap_or(0.0));
        return (floor(hinted, MIN_BODILESS_429_WAIT), true);
    };
    let global = headers.global || body_global.unwrap_or(false);
    let wait = seconds(secs);
    if global {
        (floor(wait, MIN_GLOBAL_429_WAIT), true)
    } else {
        (wait, false)
    }
}

/// Posts messages to Discord webhooks, minding the rate limits.
#[derive(Debug)]
pub struct WebhookClient {
    http: reqwest::Client,
    limiter: RateLimiter,
    /// Replaces `https://discord.com` in webhook URLs so tests can point
    /// delivery at a local stub. Never set in production.
    base_override: RwLock<Option<String>>,
}

impl Default for WebhookClient {
    fn default() -> Self {
        Self::new()
    }
}

/// The limiter's key for a webhook: a hash, so the token is not kept twice.
fn route_key(url: &str) -> u64 {
    let path = url.split_once("/api/").map_or(url, |(_, p)| p);
    let path = path.split('?').next().unwrap_or(path);
    let mut h = DefaultHasher::new();
    path.hash(&mut h);
    h.finish()
}

impl WebhookClient {
    /// A client with the default timeout.
    #[must_use]
    pub fn new() -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(DISCORD_TIMEOUT)
                .build()
                .unwrap_or_default(),
            limiter: RateLimiter::new(),
            base_override: RwLock::new(None),
        }
    }

    /// Send to `base` instead of `https://discord.com`. For tests only.
    pub fn redirect_for_tests(&self, base: &str) {
        if let Ok(mut guard) = self.base_override.write() {
            *guard = Some(base.trim_end_matches('/').to_string());
        }
    }

    fn rewrite(&self, url: &str) -> String {
        let Some(base) = self.base_override.read().ok().and_then(|g| g.clone()) else {
            return url.to_string();
        };
        for prefix in ["https://discord.com", "https://discordapp.com"] {
            if let Some(rest) = url.strip_prefix(prefix) {
                return format!("{base}{rest}");
            }
        }
        url.to_string()
    }

    /// Execute the webhook once with `body` (a Discord message object).
    /// `now` is the caller's clock, used for rate-limit bookkeeping.
    pub async fn execute(
        &self,
        url: &str,
        body: &serde_json::Value,
        now: DateTime<Utc>,
    ) -> SendOutcome {
        let route = route_key(url);
        if let Some((until, scope)) = self.limiter.blocked_until(route, now) {
            return SendOutcome::Deferred { until, scope };
        }
        let mut target = self.rewrite(url);
        target.push_str(if target.contains('?') {
            "&wait=true"
        } else {
            "?wait=true"
        });
        let resp = match self.http.post(&target).json(body).send().await {
            Ok(resp) => resp,
            Err(e) => {
                return SendOutcome::Transient {
                    detail: if e.is_timeout() {
                        format!(
                            "Discord did not answer within {} seconds",
                            DISCORD_TIMEOUT.as_secs()
                        )
                    } else if e.is_connect() {
                        "could not connect to Discord".to_string()
                    } else {
                        "the request to Discord failed".to_string()
                    },
                };
            }
        };
        let status = resp.status().as_u16();
        let headers =
            RateLimitHeaders::parse(|k| resp.headers().get(k).and_then(|v| v.to_str().ok()));
        let retry_after_header = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<f64>().ok());
        self.limiter.observe(route, &headers, now);
        let json = resp.json::<serde_json::Value>().await.ok();
        match status {
            200..=299 => SendOutcome::Sent {
                message_id: json
                    .as_ref()
                    .and_then(|v| v.get("id"))
                    .and_then(serde_json::Value::as_str)
                    .and_then(|id| id.parse().ok()),
            },
            429 => {
                let field = |k: &str| json.as_ref().and_then(|v| v.get(k));
                let (retry_after, global) = rate_limit_wait(
                    field("retry_after").and_then(serde_json::Value::as_f64),
                    field("global").and_then(serde_json::Value::as_bool),
                    retry_after_header,
                    &headers,
                );
                self.limiter.observe_429(route, retry_after, global, now);
                SendOutcome::RateLimited {
                    retry_after,
                    scope: if global {
                        LimitScope::Global
                    } else {
                        LimitScope::Route
                    },
                }
            }
            401 | 403 | 404 => SendOutcome::WebhookGone { status },
            500..=599 => SendOutcome::Transient {
                detail: format!("Discord answered HTTP {status}"),
            },
            _ => SendOutcome::Rejected { status },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{RateLimitHeaders, SendOutcome, rate_limit_wait, route_key};
    use chrono::Duration;

    #[test]
    fn route_key_ignores_host_and_query() {
        let a = route_key("https://discord.com/api/webhooks/1/tok");
        assert_eq!(
            a,
            route_key("https://discordapp.com/api/webhooks/1/tok?wait=true")
        );
        assert_eq!(a, route_key("http://127.0.0.1:9/api/webhooks/1/tok"));
        assert_ne!(a, route_key("https://discord.com/api/webhooks/2/tok"));
    }

    #[test]
    fn a_bodiless_429_waits_at_least_a_minute_and_holds_everything() {
        let none = RateLimitHeaders::default();
        assert_eq!(
            rate_limit_wait(None, None, None, &none),
            (Duration::seconds(60), true)
        );
        assert_eq!(
            rate_limit_wait(None, None, Some(300.0), &none),
            (Duration::seconds(300), true)
        );
        // Discord's own answer is trusted for a route limit…
        assert_eq!(
            rate_limit_wait(Some(0.25), Some(false), None, &none),
            (Duration::milliseconds(250), false)
        );
        // …but a global one waits at least a second.
        assert_eq!(
            rate_limit_wait(Some(0.1), Some(true), None, &none),
            (Duration::seconds(1), true)
        );
    }

    #[test]
    fn descriptions_never_need_the_url() {
        assert!(
            SendOutcome::WebhookGone { status: 404 }
                .describe()
                .contains("404")
        );
        assert_eq!(
            SendOutcome::WebhookGone { status: 401 }.status_class(),
            Some("401")
        );
        assert_eq!(
            SendOutcome::Transient {
                detail: "Discord answered HTTP 502".into()
            }
            .status_class(),
            Some("5xx")
        );
    }
}
