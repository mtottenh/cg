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

// =============================================================================
// Reconciler: settling a series whose final webhooks were lost
// =============================================================================

/// Connect a fake agent for the reservation's server that answers every
/// command (the reconciler's `status`) with MatchZy's post-series state:
/// nothing loaded, no scores.
async fn idle_agent_for(
    app: &mut TestApp,
    state: &portal_api::state::AppState,
    match_id: &str,
) -> crate::common::agent::FakeAgent {
    let server_id: uuid::Uuid =
        sqlx::query_scalar("SELECT server_id FROM server_reservations WHERE match_id = $1::uuid")
            .bind(match_id)
            .fetch_one(app.pool())
            .await
            .unwrap();
    let addr = app.start_server().await;
    let script: crate::common::agent::Script =
        std::sync::Arc::new(|_| (true, json!({"gamestate": "none"}).to_string()));
    let agent =
        crate::common::agent::FakeAgent::connect(addr, &server_id.to_string(), script).await;
    let id = portal_core::ids::GameServerId::from_uuid(server_id);
    crate::common::agent::wait_for(10, || async {
        state.agent_manager.is_connected(id).then_some(())
    })
    .await;
    agent
}

/// Age the reservation past the silence threshold and run one pass.
async fn silent_pass(app: &TestApp, state: &portal_api::state::AppState, match_id: &str) {
    sqlx::query(
        "UPDATE server_reservations SET updated_at = NOW() - INTERVAL '10 minutes' \
         WHERE match_id = $1::uuid",
    )
    .bind(match_id)
    .execute(app.pool())
    .await
    .unwrap();
    portal_api::game_server_flow::run_reservation_pass(state).await;
}

async fn reservation_state(app: &TestApp, match_id: &str) -> (String, Option<String>) {
    sqlx::query_as(
        "SELECT status, failure_reason FROM server_reservations WHERE match_id = $1::uuid",
    )
    .bind(match_id)
    .fetch_one(app.pool())
    .await
    .unwrap()
}

/// The server claim the series produced: (source, p1 score, p2 score,
/// claimed winner).
async fn server_claim(app: &TestApp, match_id: &str) -> serde_json::Value {
    let response = app
        .get_auth(&format!("/v1/matches/{match_id}/result"))
        .await;
    response.assert_status(StatusCode::OK);
    response.json::<serde_json::Value>()["data"].clone()
}

async fn participants(app: &TestApp, match_id: &str) -> (uuid::Uuid, uuid::Uuid) {
    sqlx::query_as(
        "SELECT participant1_registration_id, participant2_registration_id \
         FROM tournament_matches WHERE id = $1::uuid",
    )
    .bind(match_id)
    .fetch_one(app.pool())
    .await
    .unwrap()
}

/// Both map results arrived, `series_end` did not (429), and MatchZy reset
/// before the reconciler asked: the series is clinched 2-0 on the portal's
/// own record, so it is settled, not failed.
#[tokio::test]
async fn test_reconciler_settles_a_clinched_series_from_recorded_maps() {
    let (mut app, state) = TestApp::new_with_agent_dev_auth_and_state().await;
    let (match_id, mid, token) = live_reservation(&app, &state, "settle-clinched").await;
    seed_games(&state, &match_id, &["de_nuke", "de_ancient", "de_mirage"]).await;
    for (map, s1, s2) in [(0, 13, 9), (1, 13, 11)] {
        assert_eq!(
            post_event(&app, &token, &map_result(mid, map, s1, s2)).await,
            StatusCode::OK
        );
    }
    let _agent = idle_agent_for(&mut app, &state, &match_id).await;
    silent_pass(&app, &state, &match_id).await;

    let (status, reason) = reservation_state(&app, &match_id).await;
    assert_eq!(status, "completed", "{reason:?}");
    let claim = server_claim(&app, &match_id).await;
    let (p1, _) = participants(&app, &match_id).await;
    assert_eq!(claim["source"], "server");
    assert_eq!(claim["claimed_participant1_score"], 2);
    assert_eq!(claim["claimed_participant2_score"], 0);
    assert_eq!(claim["claimed_winner_registration_id"], p1.to_string());
}

/// Only one map was recorded in a best-of-three: nothing is clinched, so
/// the reservation still fails with the admin message.
#[tokio::test]
async fn test_reconciler_still_fails_an_unclinched_series() {
    let (mut app, state) = TestApp::new_with_agent_dev_auth_and_state().await;
    let (match_id, mid, token) = live_reservation(&app, &state, "settle-open").await;
    seed_games(&state, &match_id, &["de_nuke", "de_ancient", "de_mirage"]).await;
    assert_eq!(
        post_event(&app, &token, &map_result(mid, 0, 13, 9)).await,
        StatusCode::OK
    );
    let _agent = idle_agent_for(&mut app, &state, &match_id).await;
    silent_pass(&app, &state, &match_id).await;

    let (status, reason) = reservation_state(&app, &match_id).await;
    assert_eq!(status, "failed");
    let reason = reason.unwrap_or_default();
    assert!(reason.contains("after 1 finished map(s) (1-0"), "{reason}");
    assert_eq!(
        match_row(&app, &match_id).await,
        ("in_progress".to_string(), Some(1), Some(0))
    );
}

/// A parsed demo with generic team labels, its players on the given labels.
async fn linked_demo(
    app: &TestApp,
    match_id: &str,
    game_number: i32,
    map: &str,
    (team1_score, team2_score): (i32, i32),
    players: &[(&str, &str, Option<uuid::Uuid>)],
) {
    use portal_test::prelude::*;
    let game_id = get_game_id(app.pool(), "cs2").await;
    let demo = DemoBuilder::new()
        .game_id(game_id)
        .file_name(format!("{match_id}-{game_number}.dem"))
        .cs2_metadata(map, "team_1", "team_2", team1_score, team2_score)
        .build_persisted(app.pool())
        .await;
    for (steam, team, pid) in players {
        sqlx::query(
            "INSERT INTO demo_players (demo_id, steam_id, player_name, team_name, player_id) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(demo.id)
        .bind(*steam)
        .bind(format!("p{steam}"))
        .bind(*team)
        .bind(*pid)
        .execute(app.pool())
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO demo_match_links (demo_id, match_id, game_number, link_type) \
         VALUES ($1, $2::uuid, $3, 'auto_matched')",
    )
    .bind(demo.id)
    .bind(match_id)
    .bind(game_number)
    .execute(app.pool())
    .await
    .unwrap();
}

async fn registration_player(app: &TestApp, reg: uuid::Uuid) -> uuid::Uuid {
    sqlx::query_scalar("SELECT player_id FROM tournament_registrations WHERE id = $1")
        .bind(reg)
        .fetch_one(app.pool())
        .await
        .unwrap()
}

/// The 2026-12-06 incident: map 1's result arrived, map 2's `map_result`
/// and `series_end` were 429'd. Map 2's demo says who won — with its team
/// labels the other way round from the participants (`team_1` is
/// participant 2), so mapping by label order would have given the map to
/// the loser. The roster decides: participant 1 won map 2, the series is
/// 2-0 and it is settled.
#[tokio::test]
async fn test_reconciler_recovers_a_lost_map_from_its_demo() {
    let (mut app, state) = TestApp::new_with_agent_dev_auth_and_state().await;
    let (match_id, mid, token) = live_reservation(&app, &state, "settle-demo").await;
    seed_games(&state, &match_id, &["de_nuke", "de_ancient", "de_mirage"]).await;
    assert_eq!(
        post_event(&app, &token, &map_result(mid, 0, 16, 13)).await,
        StatusCode::OK
    );
    let (reg1, reg2) = participants(&app, &match_id).await;
    let (player1, player2) = (
        registration_player(&app, reg1).await,
        registration_player(&app, reg2).await,
    );
    // Demo team_1 (8 rounds) is participant 2; team_2 (13) is participant 1.
    linked_demo(
        &app,
        &match_id,
        2,
        "de_ancient",
        (8, 13),
        &[
            ("7001", "team_2", Some(player1)),
            ("7002", "team_1", Some(player2)),
        ],
    )
    .await;

    let _agent = idle_agent_for(&mut app, &state, &match_id).await;
    silent_pass(&app, &state, &match_id).await;

    let game: (Option<i32>, Option<i32>, Option<uuid::Uuid>) = sqlx::query_as(
        "SELECT participant1_score, participant2_score, winner_registration_id \
         FROM tournament_match_games WHERE match_id = $1::uuid AND game_number = 2",
    )
    .bind(&match_id)
    .fetch_one(app.pool())
    .await
    .unwrap();
    assert_eq!(game, (Some(13), Some(8), Some(reg1)));

    let (status, reason) = reservation_state(&app, &match_id).await;
    assert_eq!(status, "completed", "{reason:?}");
    let claim = server_claim(&app, &match_id).await;
    assert_eq!(claim["claimed_participant1_score"], 2);
    assert_eq!(claim["claimed_participant2_score"], 0);
    assert_eq!(claim["claimed_winner_registration_id"], reg1.to_string());
}

/// A demo whose players cannot be placed (nobody on either roster) is not
/// used: the lost map stays open and the series goes to an admin.
#[tokio::test]
async fn test_reconciler_ignores_a_demo_it_cannot_map_to_the_teams() {
    let (mut app, state) = TestApp::new_with_agent_dev_auth_and_state().await;
    let (match_id, mid, token) = live_reservation(&app, &state, "settle-ambiguous").await;
    seed_games(&state, &match_id, &["de_nuke", "de_ancient", "de_mirage"]).await;
    assert_eq!(
        post_event(&app, &token, &map_result(mid, 0, 16, 13)).await,
        StatusCode::OK
    );
    linked_demo(
        &app,
        &match_id,
        2,
        "de_ancient",
        (13, 8),
        &[("7101", "team_1", None), ("7102", "team_2", None)],
    )
    .await;

    let _agent = idle_agent_for(&mut app, &state, &match_id).await;
    silent_pass(&app, &state, &match_id).await;

    let winner: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT winner_registration_id FROM tournament_match_games \
         WHERE match_id = $1::uuid AND game_number = 2",
    )
    .bind(&match_id)
    .fetch_one(app.pool())
    .await
    .unwrap();
    assert!(winner.is_none());
    assert_eq!(reservation_state(&app, &match_id).await.0, "failed");
}
