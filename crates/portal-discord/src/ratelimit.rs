//! Discord rate-limit bookkeeping.
//!
//! Discord tells a client its budget in response headers
//! (`X-RateLimit-Bucket`, `-Remaining`, `-Reset-After`) and, when the budget
//! is gone, answers 429 with `retry_after` (and `global: true` when the whole
//! token or IP is limited). Every 429, like every 401 and 403, counts towards
//! Discord's invalid-request limit (10,000 per 10 minutes per IP, after which
//! Cloudflare bans the IP for all Discord traffic). So the limiter remembers
//! what Discord said and holds a send back *before* it would be refused,
//! instead of firing and eating the 429.
//!
//! The clock is passed in, so callers and tests control time.

use std::collections::HashMap;
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};

/// Past this many remembered buckets, entries whose reset has passed are
/// dropped.
const PRUNE_ABOVE: usize = 1024;

/// What a send is held back by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitScope {
    /// This route's bucket (for a webhook: that webhook).
    Route,
    /// Everything this process sends to Discord.
    Global,
}

impl LimitScope {
    /// Metric label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Route => "route",
            Self::Global => "global",
        }
    }
}

/// The rate-limit headers of one Discord response.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RateLimitHeaders {
    /// `X-RateLimit-Bucket`: routes sharing a bucket share its budget.
    pub bucket: Option<String>,
    /// `X-RateLimit-Remaining`: requests left in the bucket.
    pub remaining: Option<u32>,
    /// Seconds until the bucket refills.
    pub reset_after: Option<f64>,
    /// `X-RateLimit-Global` (set on a global 429).
    pub global: bool,
}

impl RateLimitHeaders {
    /// Read the headers through `get` (header name → value).
    pub fn parse<'a>(get: impl Fn(&str) -> Option<&'a str>) -> Self {
        Self {
            bucket: get("x-ratelimit-bucket").map(str::to_string),
            remaining: get("x-ratelimit-remaining").and_then(|v| v.trim().parse().ok()),
            reset_after: get("x-ratelimit-reset-after")
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v >= 0.0),
            global: get("x-ratelimit-global").is_some_and(|v| v.trim() == "true"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    remaining: u32,
    reset_at: DateTime<Utc>,
}

#[derive(Debug, Default)]
struct State {
    /// Route → the bucket Discord said it belongs to.
    routes: HashMap<u64, String>,
    buckets: HashMap<String, Bucket>,
    global_until: Option<DateTime<Utc>>,
}

/// Remembers Discord's rate limits. Cheap to share behind an `Arc`.
#[derive(Debug, Default)]
pub struct RateLimiter {
    state: Mutex<State>,
}

/// `seconds` as a duration, rounded up to the millisecond.
#[must_use]
pub fn seconds(secs: f64) -> Duration {
    // Clamp to a day: a garbage header must not park a target for ever.
    let ms = (secs.clamp(0.0, 86_400.0) * 1000.0).ceil();
    #[allow(clippy::cast_possible_truncation)]
    Duration::milliseconds(ms as i64)
}

impl RateLimiter {
    /// Create an empty limiter.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A limit is kept per (bucket, major parameter). Discord's
    /// `X-RateLimit-Bucket` names a *kind* of limit, and every webhook
    /// (its id and token, the major parameter, which `route` hashes) has
    /// its own budget in it: two channels sharing a bucket hash must not
    /// share a budget.
    fn bucket_key(state: &State, route: u64) -> String {
        state.routes.get(&route).map_or_else(
            || format!("route:{route:x}"),
            |bucket| format!("{bucket}:{route:x}"),
        )
    }

    /// When a send on `route` may go, if it may not go at `now`.
    pub fn blocked_until(
        &self,
        route: u64,
        now: DateTime<Utc>,
    ) -> Option<(DateTime<Utc>, LimitScope)> {
        let state = self.state.lock().ok()?;
        if let Some(until) = state.global_until.filter(|u| *u > now) {
            return Some((until, LimitScope::Global));
        }
        let bucket = state.buckets.get(&Self::bucket_key(&state, route)).copied();
        drop(state);
        let bucket = bucket?;
        (bucket.remaining == 0 && bucket.reset_at > now)
            .then_some((bucket.reset_at, LimitScope::Route))
    }

    /// Record the headers of a response on `route`.
    pub fn observe(&self, route: u64, headers: &RateLimitHeaders, now: DateTime<Utc>) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if let Some(bucket) = &headers.bucket {
            state.routes.insert(route, bucket.clone());
        }
        if let (Some(remaining), Some(reset_after)) = (headers.remaining, headers.reset_after) {
            let key = Self::bucket_key(&state, route);
            state.buckets.insert(
                key,
                Bucket {
                    remaining,
                    reset_at: now + seconds(reset_after),
                },
            );
        }
        if state.buckets.len() > PRUNE_ABOVE {
            state.buckets.retain(|_, b| b.reset_at > now);
        }
        if state.routes.len() > PRUNE_ABOVE {
            state.routes.clear();
        }
    }

    /// Record a 429 on `route`: nothing more goes on that route (or at all,
    /// when `global`) until `retry_after` has passed.
    pub fn observe_429(&self, route: u64, retry_after: Duration, global: bool, now: DateTime<Utc>) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let until = now + retry_after;
        if global {
            state.global_until = Some(state.global_until.map_or(until, |u| u.max(until)));
        } else {
            let key = Self::bucket_key(&state, route);
            state.buckets.insert(
                key,
                Bucket {
                    remaining: 0,
                    reset_at: until,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{LimitScope, RateLimitHeaders, RateLimiter, seconds};
    use chrono::{Duration, TimeZone, Utc};

    fn headers(bucket: &str, remaining: u32, reset_after: f64) -> RateLimitHeaders {
        RateLimitHeaders {
            bucket: Some(bucket.to_string()),
            remaining: Some(remaining),
            reset_after: Some(reset_after),
            global: false,
        }
    }

    #[test]
    fn parses_headers() {
        let h = RateLimitHeaders::parse(|k| match k {
            "x-ratelimit-bucket" => Some("abc"),
            "x-ratelimit-remaining" => Some("0"),
            "x-ratelimit-reset-after" => Some("1.25"),
            "x-ratelimit-global" => Some("true"),
            _ => None,
        });
        assert_eq!(
            h,
            RateLimitHeaders {
                bucket: Some("abc".into()),
                remaining: Some(0),
                reset_after: Some(1.25),
                global: true,
            }
        );
        assert_eq!(
            RateLimitHeaders::parse(|_| None),
            RateLimitHeaders::default()
        );
        let bad = RateLimitHeaders::parse(|k| (k == "x-ratelimit-reset-after").then_some("NaN"));
        assert_eq!(bad.reset_after, None);
    }

    #[test]
    fn an_exhausted_bucket_holds_sends_until_it_resets() {
        let now = Utc.with_ymd_and_hms(2026, 12, 6, 20, 0, 0).unwrap();
        let rl = RateLimiter::new();
        assert_eq!(rl.blocked_until(1, now), None);
        rl.observe(1, &headers("b1", 3, 2.0), now);
        assert_eq!(rl.blocked_until(1, now), None, "budget left");
        rl.observe(1, &headers("b1", 0, 2.0), now);
        let reset = now + Duration::seconds(2);
        assert_eq!(rl.blocked_until(1, now), Some((reset, LimitScope::Route)));
        assert_eq!(rl.blocked_until(1, reset), None, "refilled");
        // Another route is not held back by it.
        assert_eq!(rl.blocked_until(2, now), None);
    }

    #[test]
    fn webhooks_with_the_same_bucket_hash_have_their_own_budgets() {
        let now = Utc.with_ymd_and_hms(2026, 12, 6, 20, 0, 0).unwrap();
        let rl = RateLimiter::new();
        // Channel 1 used up its budget; channel 2, same bucket hash, has
        // plenty. Neither blocks or unblocks the other.
        rl.observe(1, &headers("shared", 0, 5.0), now);
        rl.observe(2, &headers("shared", 4, 5.0), now);
        assert!(rl.blocked_until(1, now).is_some(), "channel 1 is empty");
        assert_eq!(rl.blocked_until(2, now), None, "channel 2 is not");
        rl.observe(2, &headers("shared", 0, 5.0), now);
        rl.observe(1, &headers("shared", 3, 5.0), now);
        assert_eq!(rl.blocked_until(1, now), None);
        assert!(rl.blocked_until(2, now).is_some());
    }

    #[test]
    fn a_429_blocks_the_route_or_everything() {
        let now = Utc.with_ymd_and_hms(2026, 12, 6, 20, 0, 0).unwrap();
        let rl = RateLimiter::new();
        rl.observe_429(1, Duration::seconds(30), false, now);
        assert_eq!(
            rl.blocked_until(1, now),
            Some((now + Duration::seconds(30), LimitScope::Route))
        );
        assert_eq!(rl.blocked_until(2, now), None);

        rl.observe_429(1, Duration::seconds(10), true, now);
        assert_eq!(
            rl.blocked_until(2, now),
            Some((now + Duration::seconds(10), LimitScope::Global))
        );
        assert_eq!(rl.blocked_until(2, now + Duration::seconds(10)), None);
    }

    #[test]
    fn seconds_round_up_and_clamp() {
        assert_eq!(seconds(0.0011), Duration::milliseconds(2));
        assert_eq!(seconds(-5.0), Duration::zero());
        assert_eq!(seconds(1e12), Duration::days(1));
    }
}
