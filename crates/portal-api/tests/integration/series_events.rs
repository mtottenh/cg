//! Lost MatchZy events and series state (2026-12-06 incident): the
//! game-server rate limit, the per-map series score, and the reconciler
//! settling a series whose final webhooks never arrived.

use crate::common::TestApp;
use crate::game_server_flow::{
    get_game_id_str, match_to_pick_ban, post_event, seed_allocated_reservation,
    seed_available_server, state_for,
};
use crate::tournaments::create_tournament_with_matches;
use axum::http::StatusCode;
use serde_json::json;

/// A live reservation on a seeded server: (match id, MatchZy id, token).
async fn live_reservation(
    app: &TestApp,
    state: &portal_api::state::AppState,
    slug: &str,
) -> (String, i64, String) {
    let (tournament_id, match_id, _reg1, _reg2) = create_tournament_with_matches(app, slug).await;
    let game_id = get_game_id_str(app).await;
    seed_available_server(state, &game_id, &format!("{slug} box")).await;
    match_to_pick_ban(app, &tournament_id, &match_id).await;
    let (reservation, token) =
        seed_allocated_reservation(state, &match_id, &tournament_id, &game_id).await;
    let mid = reservation.matchzy_id;
    for event in ["series_start", "going_live"] {
        assert_eq!(
            post_event(
                app,
                &token,
                &json!({"event": event, "matchid": mid, "map_number": 0})
            )
            .await,
            StatusCode::OK
        );
    }
    (match_id, mid, token)
}

// =============================================================================
// Rate limiting
// =============================================================================

/// The end of a busy round on one server — kills, round_end, bomb events,
/// then map_result and series_end — all from the same IP inside a second
/// must be accepted. The old limiter (one request per 10 s after a burst of
/// 30, shared with every other /gameserver route) 429'd the tail of this.
/// Unauthenticated `/enroll` from the same IP stays limited, and draining
/// its bucket does not touch the webhooks'.
#[tokio::test]
async fn test_end_of_map_burst_is_accepted_and_enroll_stays_limited() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (_match_id, mid, token) = live_reservation(&app, &state, "burst").await;

    let start = std::time::Instant::now();
    let mut statuses = Vec::new();
    for round in 1..=4 {
        for kill in 0..10 {
            statuses.push(
                post_event(
                    &app,
                    &token,
                    &json!({
                        "event": "player_death", "matchid": mid, "map_number": 0,
                        "round_number": round, "tick": kill,
                    }),
                )
                .await,
            );
        }
        statuses.push(
            post_event(
                &app,
                &token,
                &json!({
                    "event": "round_end", "matchid": mid, "map_number": 0,
                    "round_number": round,
                    "team1": {"score": round, "series_score": 0},
                    "team2": {"score": 0, "series_score": 0},
                }),
            )
            .await,
        );
    }
    assert!(statuses.len() >= 36);
    statuses.push(
        post_event(
            &app,
            &token,
            &json!({"event": "bomb_planted", "matchid": mid, "map_number": 0, "round_number": 4}),
        )
        .await,
    );
    statuses.push(
        post_event(
            &app,
            &token,
            &json!({
                "event": "map_result", "matchid": mid, "map_number": 0,
                "team1": {"score": 13, "series_score": 1},
                "team2": {"score": 4, "series_score": 0},
            }),
        )
        .await,
    );
    let elapsed = start.elapsed();
    assert!(
        statuses.iter().all(|s| *s == StatusCode::OK),
        "every event of the burst must be accepted: {statuses:?}"
    );
    assert!(statuses.len() >= 40, "{}", statuses.len());
    // Informational: the point is the count inside a short window.
    eprintln!("{} events in {elapsed:?}", statuses.len());

    // /enroll from the same IP: limited after its burst.
    let mut enroll = Vec::new();
    for _ in 0..80 {
        let response = app
            .post_json_no_auth(
                "/v1/gameserver/enroll",
                &json!({"enrollment_token": "cge_not_a_real_token", "csr_pem": "x"}),
            )
            .await;
        enroll.push(response.status);
    }
    assert!(
        enroll.contains(&StatusCode::TOO_MANY_REQUESTS),
        "enroll must still be rate limited: {enroll:?}"
    );
    assert_ne!(enroll[0], StatusCode::TOO_MANY_REQUESTS);

    // The webhook bucket is separate: still accepted.
    assert_eq!(
        post_event(
            &app,
            &token,
            &json!({"event": "round_end", "matchid": mid, "map_number": 1, "round_number": 1}),
        )
        .await,
        StatusCode::OK
    );
}

// =============================================================================
// Per-map series score
// =============================================================================

/// Create the game rows the veto would have (maps in play order).
async fn seed_games(state: &portal_api::state::AppState, match_id: &str, maps: &[&str]) {
    use portal_domain::repositories::{CreateTournamentMatchGame, TournamentMatchGameRepository};
    for (i, map) in maps.iter().enumerate() {
        state
            .tournament_match_game_repo
            .create(CreateTournamentMatchGame {
                match_id: match_id.parse().unwrap(),
                game_number: i32::try_from(i + 1).unwrap(),
                map_id: Some((*map).to_string()),
            })
            .await
            .unwrap();
    }
}

fn map_result(mid: i64, map_number: i64, s1: i64, s2: i64) -> serde_json::Value {
    json!({
        "event": "map_result", "matchid": mid, "map_number": map_number,
        "winner": {"side": "2", "team": if s1 > s2 { "team1" } else { "team2" }},
        "team1": {"score": s1, "series_score": 0},
        "team2": {"score": s2, "series_score": 0},
    })
}

async fn match_row(app: &TestApp, match_id: &str) -> (String, Option<i32>, Option<i32>) {
    sqlx::query_as(
        "SELECT status, participant1_score, participant2_score \
         FROM tournament_matches WHERE id = $1::uuid",
    )
    .bind(match_id)
    .fetch_one(app.pool())
    .await
    .unwrap()
}

/// Each `map_result` updates the match's maps-won tally while the series
/// is still being played, without deciding the match.
#[tokio::test]
async fn test_map_result_updates_the_series_score() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (match_id, mid, token) = live_reservation(&app, &state, "map-tally").await;
    seed_games(&state, &match_id, &["de_nuke", "de_ancient", "de_mirage"]).await;

    assert_eq!(
        post_event(&app, &token, &map_result(mid, 0, 13, 9)).await,
        StatusCode::OK
    );
    assert_eq!(
        match_row(&app, &match_id).await,
        ("in_progress".to_string(), Some(1), Some(0))
    );

    assert_eq!(
        post_event(&app, &token, &map_result(mid, 1, 7, 13)).await,
        StatusCode::OK
    );
    let (status, p1, p2) = match_row(&app, &match_id).await;
    assert_eq!((status.as_str(), p1, p2), ("in_progress", Some(1), Some(1)));
    let winner: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT winner_registration_id FROM tournament_matches WHERE id = $1::uuid",
    )
    .bind(&match_id)
    .fetch_one(app.pool())
    .await
    .unwrap();
    assert!(winner.is_none(), "a map result must not decide the match");
}
