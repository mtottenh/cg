//! Game-server integration routes.
//!
//! `admin_routes` mounts under `/admin/game-servers` (JWT +
//! `admin.servers.manage`). `agent_routes` mounts under `/gameserver` —
//! machine-facing endpoints authenticated by enrollment tokens / client
//! certificates, excluded from the public OpenAPI spec.

use super::rate_limit::{RateLimit, limit_per_ip};
use crate::handlers::game_servers::{
    admin, agent, console, match_server, matchzy, substitutions, updates,
};
use crate::state::AppState;
use axum::Router;
use axum::routing::{get, post};

/// Limit for the UNAUTHENTICATED agent endpoint (`/enroll`, §6.2): a strict
/// per-IP bucket against enrollment-token guessing.
///
/// * `PORTAL_GAMESERVER_RATE_BURST` — bucket size (default 30)
/// * `PORTAL_GAMESERVER_RATE_PER_SECOND` — sustained requests per second
///   (default 10; fractions allowed, e.g. `0.2` = one every 5 s)
///
/// Before 2026-12 these two variables governed EVERY `/gameserver` route and
/// `PER_SECOND` was (mis)read by `tower_governor` as a replenish interval in
/// seconds, so the default meant one request per 10 s. The names are kept;
/// the value is now a true rate. The production stopgap
/// (`PER_SECOND=1`, `BURST=300`) therefore still means 1 req/s with a burst
/// of 300 — it happens to read the same under both interpretations — and now
/// only applies to `/enroll`.
const ENROLL_DEFAULT: RateLimit = RateLimit {
    burst: 30,
    per_second: 10.0,
};

/// Flood guard for the token/certificate-authenticated machine endpoints:
/// the MatchZy webhooks (`/events`, `/backups`, `/match-config`, `/demos`)
/// and the agent channel (`/agent/ws`, `/renew`).
///
/// Sized so real match traffic can never reach it. One CS2 server peaks at
/// the end of a round / map: up to 10 `player_death` plus `round_end`,
/// bomb events, a round backup, and at map end `map_result`, `series_end`
/// and the demo upload — call it 40 requests within a second or two, then
/// about one per second on average. Several servers can share one host IP,
/// so the defaults allow 25 such servers bursting at once (burst 1000) and
/// 200 req/s sustained. The requests are authenticated per reservation (or
/// per server) by the handlers; this only bounds what one IP can make the
/// API do before that check.
///
/// * `PORTAL_GAMESERVER_MATCH_RATE_BURST` — bucket size (default 1000)
/// * `PORTAL_GAMESERVER_MATCH_RATE_PER_SECOND` — sustained req/s (default 200)
const MATCH_TRAFFIC_DEFAULT: RateLimit = RateLimit {
    burst: 1000,
    per_second: 200.0,
};

/// Admin registry routes (mounted at `/admin/game-servers`).
pub fn admin_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/",
            get(admin::list_game_servers).post(admin::create_game_server),
        )
        .route(
            "/{server_id}",
            get(admin::get_game_server)
                .patch(admin::update_game_server)
                .delete(admin::delete_game_server),
        )
        .route(
            "/{server_id}/enrollment-token",
            post(admin::mint_enrollment_token),
        )
        .route("/{server_id}/revoke", post(admin::revoke_agent))
        .route("/{server_id}/command", post(console::send_command))
        .route("/{server_id}/console", get(console::get_console))
        .route(
            "/{server_id}/console/history",
            get(console::get_console_history),
        )
        .route("/{server_id}/console/map", post(console::change_map))
        .route("/{server_id}/console/action", post(console::run_action))
        .route(
            "/{server_id}/password/reapply",
            post(console::reapply_password),
        )
        .route(
            "/{server_id}/updates",
            get(updates::get_updates).post(updates::start_update),
        )
        .route("/{server_id}/updates/check", post(updates::check_updates))
        .route(
            "/{server_id}/updates/repair-config",
            post(updates::repair_config),
        )
        .route(
            "/{server_id}/updates/{job_id}",
            get(updates::get_update_job),
        )
        .route(
            "/{server_id}/matchzy-overrides",
            get(updates::get_matchzy_overrides).put(updates::set_matchzy_overrides),
        )
        .route(
            "/{server_id}/bookings",
            get(admin::list_bookings).post(admin::create_booking),
        )
        .route(
            "/{server_id}/bookings/{booking_id}",
            axum::routing::delete(admin::delete_booking),
        )
}

/// Agent-facing routes (mounted at `/gameserver`).
pub fn agent_routes() -> Router<AppState> {
    let enroll = limit_per_ip(
        Router::new().route("/enroll", post(agent::enroll)),
        RateLimit::from_env(
            "PORTAL_GAMESERVER_RATE_BURST",
            "PORTAL_GAMESERVER_RATE_PER_SECOND",
            ENROLL_DEFAULT,
        ),
    );
    let authenticated = limit_per_ip(
        authenticated_agent_routes(),
        RateLimit::from_env(
            "PORTAL_GAMESERVER_MATCH_RATE_BURST",
            "PORTAL_GAMESERVER_MATCH_RATE_PER_SECOND",
            MATCH_TRAFFIC_DEFAULT,
        ),
    );
    enroll.merge(authenticated)
}

/// Every `/gameserver` route except `/enroll`: each authenticates the
/// caller (mTLS serial or per-reservation / per-server bearer token).
fn authenticated_agent_routes() -> Router<AppState> {
    Router::new()
        .route("/renew", post(agent::renew))
        .route("/agent/ws", get(agent::ws_upgrade))
        .route("/match-config/{matchzy_id}", get(matchzy::get_match_config))
        .route("/events", post(matchzy::post_event))
        .route(
            "/backups",
            post(matchzy::post_backup)
                .layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024)),
        )
        .route("/backups/{matchzy_id}/{filename}", get(matchzy::get_backup))
        // CS2 demos run 100-300 MB; the global 16 MiB default would reject
        // every upload. Cap at 1 GiB (matched by a Caddy path override).
        .route(
            "/demos",
            post(matchzy::post_demo)
                .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024 * 1024)),
        )
}

/// Match-facing server routes (mounted at `/matches`).
pub fn match_server_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/{match_id}/server",
            get(match_server::get_match_server).delete(match_server::cancel_match_server),
        )
        .route(
            "/{match_id}/server/assign",
            post(match_server::assign_match_server),
        )
        .route(
            "/{match_id}/server/reload",
            post(match_server::reload_match_server),
        )
        .route(
            "/{match_id}/server/roster-check",
            get(match_server::match_server_roster_check),
        )
        .route(
            "/{match_id}/server/restore",
            post(match_server::restore_match_server),
        )
        .route(
            "/{match_id}/substitutions",
            get(substitutions::list_substitutions).post(substitutions::create_substitution),
        )
        .route(
            "/{match_id}/substitutions/options",
            get(substitutions::substitution_options),
        )
        .route(
            "/{match_id}/substitutions/candidates",
            get(substitutions::substitution_candidates),
        )
        .route(
            "/{match_id}/substitutions/{substitution_id}",
            axum::routing::delete(substitutions::cancel_substitution),
        )
        .route(
            "/{match_id}/substitutions/{substitution_id}/approve",
            post(substitutions::approve_substitution),
        )
        .route(
            "/{match_id}/substitutions/{substitution_id}/reject",
            post(substitutions::reject_substitution),
        )
}
