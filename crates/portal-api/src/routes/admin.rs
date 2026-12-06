//! Admin routes.

use axum::Router;
use axum::routing::{delete, get, patch, post};

use crate::handlers::{
    admin, bans, demos, dispute, forfeit, leagues, notifications, progression, result_reviews,
    results, roles, tournaments, uploads,
};
use crate::state::AppState;

/// Create routes for admin endpoints.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/stats", get(admin::get_stats))
        // Content takedown: a player's images, by an admin.
        .route(
            "/players/{player_id}/avatar",
            delete(uploads::admin_delete_player_avatar),
        )
        .route(
            "/players/{player_id}/banner",
            delete(uploads::admin_delete_player_banner),
        )
        // Every league regardless of status or membership — the admin
        // leagues screen's source of truth.
        .route("/leagues", get(leagues::admin_list_leagues))
        // Ban routes
        .route("/bans", get(bans::list_bans).post(bans::create_ban))
        .route("/bans/{id}", get(bans::get_ban))
        .route("/bans/{id}/lift", post(bans::lift_ban))
        .route("/users/{user_id}/bans", get(bans::get_user_bans))
        // Role routes
        .route("/roles", get(roles::list_roles).post(roles::create_role))
        .route(
            "/roles/{role_id}",
            get(roles::get_role)
                .patch(roles::update_role)
                .delete(roles::delete_role),
        )
        .route(
            "/roles/{role_id}/permissions",
            post(roles::add_permission_to_role),
        )
        .route(
            "/roles/{role_id}/permissions/{permission_id}",
            delete(roles::remove_permission_from_role),
        )
        // Permission routes
        .route("/permissions", get(roles::list_permissions))
        // User role assignment routes
        .route(
            "/users/{user_id}/roles",
            get(roles::get_user_roles).post(roles::assign_role_to_user),
        )
        .route(
            "/users/{user_id}/roles/{role_id}",
            delete(roles::revoke_role_from_user),
        )
        // Tournament admin routes
        .route(
            "/tournaments/{tournament_id}/matches/{match_id}/transition",
            post(tournaments::admin_match_transition),
        )
        .route(
            "/tournaments/{tournament_id}/matches/{match_id}/schedule",
            post(tournaments::admin_schedule_match),
        )
        // Match rescue: get a stuck match moving again from the admin UI.
        .route(
            "/tournaments/{tournament_id}/matches/{match_id}/reset",
            post(tournaments::admin_reset_match),
        )
        .route(
            "/tournaments/{tournament_id}/notification-settings",
            get(notifications::get_notification_settings)
                .put(notifications::update_notification_settings),
        )
        .route(
            "/tournaments/{tournament_id}/notification-settings/test",
            post(notifications::test_notification_settings),
        )
        .route(
            "/tournaments/{tournament_id}/notification-deliveries",
            get(notifications::list_notification_deliveries),
        )
        .route(
            "/tournaments/{tournament_id}/notification-deliveries/{delivery_id}/retry",
            post(notifications::retry_notification_delivery),
        )
        .route(
            "/tournaments/{tournament_id}/matches/{match_id}/check-in-window",
            post(tournaments::admin_set_check_in_window),
        )
        .route(
            "/tournaments/{tournament_id}/matches/{match_id}/veto/reset",
            post(tournaments::admin_reset_veto),
        )
        .route(
            "/tournaments/{tournament_id}/matches/{match_id}/completion/retry",
            post(tournaments::admin_retry_completion),
        )
        .route(
            "/tournaments/{tournament_id}/matches/{match_id}/diagnostics",
            get(tournaments::admin_match_diagnostics),
        )
        .route(
            "/tournaments/{tournament_id}/matches/{match_id}/lineups/rebuild",
            post(tournaments::admin_rebuild_lineups),
        )
        // Swiss next round generation
        .route(
            "/tournaments/{tournament_id}/generate-next-round",
            post(tournaments::admin_generate_next_swiss_round),
        )
        // P-72: the only operator-reachable way to correct a score that was
        // confirmed (or auto-confirmed) wrong with no dispute raised. Every
        // other score-writing admin path is keyed on a dispute id.
        .route(
            "/tournaments/{tournament_id}/matches/{match_id}/result-override",
            post(results::admin_override_match_result),
        )
        .route(
            "/tournaments/{tournament_id}/matches/{match_id}/result-overrides",
            get(results::admin_list_match_result_overrides),
        )
        // P-149: the generic entity-changes audit read the route above is a
        // specialisation of — until it existed, only portal-cli could read
        // the audit spine.
        .route(
            "/audit/entity-changes",
            get(results::admin_list_entity_changes),
        )
        // Progression admin routes
        .route(
            "/matches/{match_id}/progression/revert",
            post(progression::revert_progression),
        )
        .route(
            "/matches/{match_id}/progression/reapply",
            post(progression::reapply_progression),
        )
        .route(
            "/matches/{match_id}/progression/process",
            post(progression::process_progression),
        )
        // Forfeit admin routes
        .route(
            "/tournaments/{tournament_id}/matches/{match_id}/forfeit",
            post(forfeit::admin_forfeit_match),
        )
        .route(
            "/tournaments/{tournament_id}/matches/{match_id}/double-forfeit",
            post(forfeit::admin_double_forfeit),
        )
        .route(
            "/tournaments/{tournament_id}/registrations/{registration_id}/disqualify",
            post(forfeit::admin_disqualify),
        )
        // Dispute admin routes
        .route("/disputes", get(dispute::admin_list_disputes))
        .route(
            "/disputes/{dispute_id}/messages",
            post(dispute::admin_add_message),
        )
        .route(
            "/disputes/{dispute_id}/assign",
            post(dispute::admin_assign_dispute),
        )
        .route(
            "/disputes/{dispute_id}/resolve/uphold",
            post(dispute::admin_resolve_uphold),
        )
        .route(
            "/disputes/{dispute_id}/resolve/overturn",
            post(dispute::admin_resolve_overturn),
        )
        .route(
            "/disputes/{dispute_id}/resolve/rematch",
            post(dispute::admin_resolve_rematch),
        )
        .route(
            "/disputes/{dispute_id}/resolve/adjusted",
            post(dispute::admin_resolve_adjusted),
        )
        .route(
            "/disputes/{dispute_id}/resolve/double-dq",
            post(dispute::admin_resolve_double_dq),
        )
        // Demo admin routes
        .route("/demos/{id}", delete(demos::delete_demo))
        .route("/demos/{id}/notes", patch(demos::set_demo_notes))
        .route("/demos", post(demos::catalog_demo))
        .route("/demos/batch", post(demos::batch_catalog_demos))
        .route("/demos/stats", get(demos::get_demo_status_counts))
        // Read-only bucket explorer. Every route is gated on the
        // DEMO_BUCKET_ALLOWLIST — see handlers::demos::ensure_bucket_allowed.
        // Declared before "/demos/{id}" cannot shadow these because the
        // literal "buckets" segment is more specific than the {id} capture.
        .route("/demos/buckets", get(demos::list_demo_buckets))
        .route(
            "/demos/buckets/{bucket}/objects",
            get(demos::browse_demo_bucket),
        )
        .route(
            "/demos/buckets/{bucket}/download",
            get(demos::download_bucket_object),
        )
        .route("/demos/{id}/stats", post(demos::submit_demo_stats))
        .route(
            "/demos/{id}/stats-failed",
            post(demos::mark_demo_stats_failed),
        )
        .route("/demos/{id}/categorize", post(demos::categorize_demo))
        .route("/demos/{id}/visibility", post(demos::set_demo_visibility))
        .route("/demos/{id}/associate", post(demos::associate_demo))
        // P-74: requeue a failed demo (the "Retry Processing" control)
        .route("/demos/{id}/requeue", post(demos::requeue_demo))
        .route("/demos/{id}/link", post(demos::link_demo_to_match))
        .route(
            "/demos/process-unlinked",
            post(demos::process_unlinked_demos),
        )
        .route(
            "/demos/auto-link",
            get(demos::get_auto_link_setting).put(demos::update_auto_link_setting),
        )
        .route(
            "/demos/{demo_id}/link/{match_id}",
            delete(demos::unlink_demo_from_match),
        )
        // Ingestion-pipeline operator reads (P-73). Admin-authenticated
        // equivalents of the `X-API-Key` /v1/internal reads — the internal
        // routes stay service-only and are never exposed to the browser.
        .route("/pipeline/overview", get(demos::get_pipeline_overview))
        .route("/pipeline/tracking", get(demos::list_pipeline_tracking))
        // MatchZy server-upload route (docs/demo-ingestion-admin-design.md §4.2).
        .route("/pipeline/uploads", get(demos::list_pipeline_uploads))
        .route(
            "/pipeline/uploads/missing",
            get(demos::list_pipeline_missing_uploads),
        )
        // The one write on this surface: bringing a paused or backed-off
        // tracking entry back into the poller's work list.
        .route(
            "/pipeline/tracking/{id}/resume",
            post(demos::resume_pipeline_tracking),
        )
        .route(
            "/pipeline/discovered-matches",
            get(demos::list_pipeline_discovered_matches),
        )
        // Recovery for matches a worker bug wrote off — see the handler.
        .route(
            "/pipeline/discovered-matches/requeue",
            post(demos::requeue_pipeline_discovered_matches),
        )
        .route(
            "/pipeline/discovered-matches/{id}/requeue",
            post(demos::requeue_pipeline_discovered_match),
        )
        // Result review admin routes
        .route("/result-reviews", get(result_reviews::list_pending_reviews))
        .route(
            "/result-reviews/{id}",
            get(result_reviews::get_result_review_by_id),
        )
        .route(
            "/result-reviews/{id}/approve",
            post(result_reviews::approve_result_review),
        )
        .route(
            "/result-reviews/{id}/reject",
            post(result_reviews::reject_result_review),
        )
}
