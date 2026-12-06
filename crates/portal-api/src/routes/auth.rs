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
//! Two independent per-IP buckets:
//!
//! * **Credential endpoints** (`/login`, `/register`) — the brute-force and
//!   Argon2 surface. Default: a burst of 20, then 1 req/s sustained. Enough
//!   for a LAN event behind one address to sign in, far too slow to walk a
//!   credential dictionary. Override with `PORTAL_AUTH_LOGIN_RATE_BURST` /
//!   `PORTAL_AUTH_LOGIN_RATE_PER_SECOND`.
//! * **Everything else** (`/refresh`, `/logout*`, Steam sign-in) — default
//!   burst 20, 5 req/s sustained. A browser full of tabs refreshing tokens
//!   must not be throttled by someone hammering `/login` from the same
//!   address. Override with `PORTAL_AUTH_RATE_BURST` /
//!   `PORTAL_AUTH_RATE_PER_SECOND`.
//!
//! Rates are requests per second; fractions are allowed (`0.2` = one
//! request every 5 s).
//!
//! Until 2026-12 the rate was handed to `tower_governor`'s `per_second`,
//! which reads it as a replenish INTERVAL in seconds — the documented
//! "5 req/s" was really one request every 5 s. See `routes/rate_limit.rs`.

use super::rate_limit::{RateLimit, limit_per_ip, trust_forwarded_for};
use crate::handlers::{auth, steam_auth};
use crate::state::AppState;
use axum::Router;
use axum::routing::{get, post};

/// `/refresh`, `/logout*`, Steam sign-in.
const DEFAULT_LIMIT: RateLimit = RateLimit {
    burst: 20,
    per_second: 5.0,
};

/// `/login`, `/register`: the credential (brute-force, Argon2) surface.
pub const DEFAULT_LOGIN_LIMIT: RateLimit = RateLimit {
    burst: 20,
    per_second: 1.0,
};

/// The `/login` + `/register` limit from `PORTAL_AUTH_LOGIN_RATE_*`, or
/// [`DEFAULT_LOGIN_LIMIT`].
#[must_use]
pub fn login_limit_from_env() -> RateLimit {
    RateLimit::from_env(
        "PORTAL_AUTH_LOGIN_RATE_BURST",
        "PORTAL_AUTH_LOGIN_RATE_PER_SECOND",
        DEFAULT_LOGIN_LIMIT,
    )
}

/// The credential endpoints, without the limiter layer.
fn credential_routes() -> Router<AppState> {
    Router::new()
        .route("/register", post(auth::register))
        .route("/login", post(auth::login))
}

/// The other rate-limited auth endpoints, without the limiter layer.
fn session_routes() -> Router<AppState> {
    Router::new()
        .route("/refresh", post(auth::refresh))
        .route("/logout", post(auth::logout))
        .route("/logout-all", post(auth::logout_all))
        // Steam OpenID sign-in is limited like refresh: the callback is
        // signed by Steam, so it is no password-guessing surface.
        .route("/steam/login", get(steam_auth::steam_login))
        .route("/steam/callback", get(steam_auth::steam_callback))
}

/// Auth routes. `login_limit` replaces the credential bucket's
/// environment-configured limit (tests); `None` reads the environment.
pub fn routes(login_limit: Option<RateLimit>) -> Router<AppState> {
    if trust_forwarded_for() {
        tracing::warn!(
            "PORTAL_TRUST_FORWARDED_FOR is set — auth rate limiting keys on X-Forwarded-For/X-Real-IP. \
             Only safe when a trusted proxy that overwrites those headers is the sole path to this listener."
        );
    }
    let credentials = limit_per_ip(
        credential_routes(),
        login_limit.unwrap_or_else(login_limit_from_env),
    );
    let sessions = limit_per_ip(
        session_routes(),
        RateLimit::from_env(
            "PORTAL_AUTH_RATE_BURST",
            "PORTAL_AUTH_RATE_PER_SECOND",
            DEFAULT_LIMIT,
        ),
    );
    credentials.merge(sessions)
}
