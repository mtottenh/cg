//! Shared per-IP token-bucket construction for the `tower_governor` layers.
//!
//! # Why this exists
//!
//! `tower_governor`'s `GovernorConfigBuilder::per_second(n)` does NOT mean
//! "n requests per second": it sets the *replenish interval* to `n` seconds
//! (one token every `n` s). Every limiter here used to pass a requests-per-
//! second figure into it, so `PORTAL_GAMESERVER_RATE_PER_SECOND=10` meant one
//! request every ten seconds — which, shared by every MatchZy webhook from a
//! game server's IP, drained during the first busy round and dropped
//! `map_result` / `series_end` with 429s (MatchZy never retries).
//!
//! [`RateLimit`] carries a real rate (requests per second, fractional rates
//! allowed) and converts it to the replenish period governor wants.
//!
//! # Client IP
//!
//! Keyed on the TCP peer address unless `PORTAL_TRUST_FORWARDED_FOR` opts in
//! to forwarded headers — see `routes/auth.rs` for the full rationale.

use crate::state::AppState;
use axum::Router;
use std::sync::Arc;
use std::time::Duration;
use tower_governor::GovernorLayer;
use tower_governor::governor::GovernorConfigBuilder;
use tower_governor::key_extractor::{PeerIpKeyExtractor, SmartIpKeyExtractor};

/// A per-IP token bucket: `burst` requests at once, refilled at
/// `per_second` requests per second.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RateLimit {
    /// Bucket capacity (requests that may arrive back to back).
    pub burst: u32,
    /// Sustained refill rate in requests per second (> 0; may be < 1).
    pub per_second: f64,
}

impl RateLimit {
    /// Read `burst_var` / `rate_var` from the environment, falling back to
    /// the given defaults for unset or invalid values. A burst of 0 is
    /// clamped to 1; a rate that is not a positive finite number falls back
    /// to the default (a zero rate would never refill the bucket).
    #[must_use]
    pub fn from_env(burst_var: &str, rate_var: &str, default: Self) -> Self {
        Self::parse(
            std::env::var(burst_var).ok().as_deref(),
            std::env::var(rate_var).ok().as_deref(),
            default,
        )
    }

    /// [`Self::from_env`] over explicit values (testable without touching
    /// the process environment).
    #[must_use]
    pub fn parse(burst: Option<&str>, per_second: Option<&str>, default: Self) -> Self {
        let burst = burst
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(default.burst)
            .max(1);
        let per_second = per_second
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|r| r.is_finite() && *r > 0.0)
            .unwrap_or(default.per_second);
        Self { burst, per_second }
    }

    /// The interval after which one token is replenished — what governor's
    /// builder actually takes. Never zero (governor rejects that).
    #[must_use]
    pub fn replenish_period(&self) -> Duration {
        let nanos = (1e9 / self.per_second).round();
        // Clamp: >1e9 req/s rounds to 0; tiny rates would overflow u64.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let nanos = nanos.clamp(1.0, u64::MAX as f64) as u64;
        Duration::from_nanos(nanos)
    }
}

/// Whether to key the rate limiter on forwarded headers instead of the TCP
/// peer address. Off unless explicitly enabled — see `routes/auth.rs`.
#[must_use]
pub fn trust_forwarded_for() -> bool {
    std::env::var("PORTAL_TRUST_FORWARDED_FOR").is_ok_and(|v| {
        let v = v.trim().to_ascii_lowercase();
        v == "true" || v == "1" || v == "yes"
    })
}

/// Wrap `routes` in a per-client-IP token bucket.
pub fn limit_per_ip(routes: Router<AppState>, limit: RateLimit) -> Router<AppState> {
    // The two extractors are distinct types, so the layer has to be built
    // (and applied) inside each arm rather than swapped in as a value.
    let period = limit.replenish_period();
    if trust_forwarded_for() {
        let config = GovernorConfigBuilder::default()
            .period(period)
            .burst_size(limit.burst)
            .key_extractor(SmartIpKeyExtractor)
            .finish()
            .expect("valid governor config: burst >= 1, period > 0");
        routes.layer(GovernorLayer {
            config: Arc::new(config),
        })
    } else {
        let config = GovernorConfigBuilder::default()
            .period(period)
            .burst_size(limit.burst)
            .key_extractor(PeerIpKeyExtractor)
            .finish()
            .expect("valid governor config: burst >= 1, period > 0");
        routes.layer(GovernorLayer {
            config: Arc::new(config),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::RateLimit;
    use std::time::Duration;

    const DEFAULT: RateLimit = RateLimit {
        burst: 30,
        per_second: 10.0,
    };

    #[test]
    fn rate_is_requests_per_second_not_a_replenish_interval() {
        assert_eq!(DEFAULT.replenish_period(), Duration::from_millis(100));
        let one = RateLimit {
            burst: 1,
            per_second: 1.0,
        };
        assert_eq!(one.replenish_period(), Duration::from_secs(1));
        let slow = RateLimit {
            burst: 1,
            per_second: 0.2,
        };
        assert_eq!(slow.replenish_period(), Duration::from_secs(5));
    }

    #[test]
    fn env_values_parse_and_invalid_ones_fall_back() {
        // The production stopgap (PER_SECOND=1, BURST=300).
        assert_eq!(
            RateLimit::parse(Some("300"), Some("1"), DEFAULT),
            RateLimit {
                burst: 300,
                per_second: 1.0
            }
        );
        assert_eq!(RateLimit::parse(None, None, DEFAULT), DEFAULT);
        assert_eq!(
            RateLimit::parse(Some("0"), Some("0"), DEFAULT),
            RateLimit {
                burst: 1,
                per_second: 10.0
            }
        );
        assert_eq!(RateLimit::parse(Some("x"), Some("-3"), DEFAULT), DEFAULT);
        assert_eq!(
            RateLimit::parse(None, Some("0.5"), DEFAULT).replenish_period(),
            Duration::from_secs(2)
        );
    }

    #[test]
    fn extreme_rates_still_give_a_valid_period() {
        let fast = RateLimit {
            burst: 1,
            per_second: 1e12,
        };
        assert_eq!(fast.replenish_period(), Duration::from_nanos(1));
        let glacial = RateLimit {
            burst: 1,
            per_second: 1e-30,
        };
        assert!(glacial.replenish_period() > Duration::from_secs(1));
    }
}
