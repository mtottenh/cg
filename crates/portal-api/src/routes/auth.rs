//! Auth routes.
//!
//! `/auth/*` is the one surface of the API where unauthenticated callers can
//! reach a CPU-heavy code path (Argon2id) and the account store. Without a
//! rate limit, a tiny botnet can both brute-force credentials and stall the
//! runtime (C4 offloads Argon2 to `spawn_blocking`, which keeps the request
//! path non-blocking, but does not bound per-IP throughput). This module
//! wraps the auth endpoints with a per-IP token-bucket via `tower_governor`.
//!
//! # Client IP
//!
//! The limiter keys on the **TCP peer address** by default
//! ([`PeerIpKeyExtractor`]). Forwarded headers (`X-Forwarded-For`,
//! `X-Real-IP`, `Forwarded`) are client-controlled: if the API can be
//! reached directly, an attacker rotates the header value and gets a fresh
//! token bucket per request, which defeats the brute-force limit entirely.
//!
//! Behind a reverse proxy that *overwrites* the forwarded chain (our Caddy
//! deployment sets `header_up X-Forwarded-For {remote}`), the peer address
//! is the proxy and every user shares one bucket — there you want the
//! forwarded-header extractor. Opt in explicitly with:
//!
//! * `PORTAL_TRUST_FORWARDED_FOR=true` — key on X-Forwarded-For / X-Real-IP
//!   ([`SmartIpKeyExtractor`]). Only set this when a trusted proxy is the
//!   *only* path to the listener (bind loopback and/or firewall port 3000).
//!
//! Default (unset or anything other than `true`/`1`): peer IP.
//!
//! # Tuning
//!
//! Defaults: a burst of 20 requests, 5 req/s sustained. Generous enough that
//! integration tests (which hammer login/register) and a LAN event behind one
//! address don't trip the limiter, tight enough that a single IP can't spam a
//! millions-long credential dictionary. Override via:
//!
//! * `PORTAL_AUTH_RATE_BURST` — burst size (requests)
//! * `PORTAL_AUTH_RATE_PER_SECOND` — sustained rate (requests per second;
//!   fractions allowed, e.g. `0.2` = one request every 5 s)
//!
//! Until 2026-12 the rate was handed to `tower_governor`'s `per_second`,
//! which reads it as a replenish INTERVAL in seconds — the documented
//! "5 req/s" was really one request every 5 s. See `routes/rate_limit.rs`.

use super::rate_limit::{RateLimit, limit_per_ip, trust_forwarded_for};
use crate::handlers::{auth, steam_auth};
use crate::state::AppState;
use axum::Router;
use axum::routing::{get, post};

const DEFAULT_LIMIT: RateLimit = RateLimit {
    burst: 20,
    per_second: 5.0,
};

/// The rate-limited auth endpoints, without the limiter layer.
fn auth_routes() -> Router<AppState> {
    Router::new()
        .route("/register", post(auth::register))
        .route("/login", post(auth::login))
        .route("/refresh", post(auth::refresh))
        .route("/logout", post(auth::logout))
        .route("/logout-all", post(auth::logout_all))
        // Steam OpenID sign-in shares the same per-IP limiter — the
        // callback reaches the account store just like login does.
        .route("/steam/login", get(steam_auth::steam_login))
        .route("/steam/callback", get(steam_auth::steam_callback))
}

/// Auth routes.
pub fn routes() -> Router<AppState> {
    if trust_forwarded_for() {
        tracing::warn!(
            "PORTAL_TRUST_FORWARDED_FOR is set — auth rate limiting keys on X-Forwarded-For/X-Real-IP. \
             Only safe when a trusted proxy that overwrites those headers is the sole path to this listener."
        );
    }
    limit_per_ip(
        auth_routes(),
        RateLimit::from_env(
            "PORTAL_AUTH_RATE_BURST",
            "PORTAL_AUTH_RATE_PER_SECOND",
            DEFAULT_LIMIT,
        ),
    )
}
