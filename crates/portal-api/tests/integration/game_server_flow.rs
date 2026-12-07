//! MatchZy Phase 2/3 integration tests: allocation predicate, the event
//! webhook (auth, dedupe, full series pipeline), and connect-info gating.
//!
//! Reservations are seeded through the same repositories the flow uses
//! (via an AppState sharing the TestApp database); MatchZy's side of the
//! conversation is replayed as raw webhook POSTs — the §2.2 payload
//! quirks (scores, "3"/"2" sides) are baked into the fixtures.

use crate::common::TestApp;
use crate::tournaments::create_tournament_with_matches;
use axum::http::StatusCode;
use chrono::{Duration, Utc};
use portal_api::state::AppState;
use portal_core::ids::{GameServerId, ServerReservationId, TournamentMatchId};
use portal_core::types::{AgentGamestate, ReservationStatus};
use portal_domain::entities::HeartbeatUpdate;
use portal_domain::repositories::{
    CreateGameServer, CreateServerBooking, CreateServerReservation, ServerReservationRepository,
};
use portal_domain::services::game_server::hash_token;
use serde_json::json;

pub(crate) async fn state_for(app: &TestApp) -> AppState {
    AppState::new(app.pool().clone(), "test-jwt-secret").await
}

/// Register a server and give it a fresh idle heartbeat so the §6.7
/// allocation predicate accepts it.
pub(crate) async fn seed_available_server(
    state: &AppState,
    game_id: &str,
    name: &str,
) -> GameServerId {
    let server = state
        .game_server_registry
        .register(CreateGameServer {
            id: GameServerId::new(),
            name: name.to_string(),
            game_id: game_id.parse().unwrap(),
            ip_address: "203.0.113.50".parse().unwrap(),
            port: 27015,
            gotv_port: Some(27020),
            region: "test".to_string(),
        })
        .await
        .unwrap();
    state
        .game_server_registry
        .record_heartbeat(
            server.id,
            HeartbeatUpdate {
                agent_version: "test".into(),
                rcon_ok: true,
                gamestate: Some(AgentGamestate::None),
                reported_matchzy_id: None,
                last_map: None,
                last_player_count: None,
                status_output: None,
            },
            false,
        )
        .await
        .unwrap();
    server.id
}

/// Create a pending reservation with a known event token, then allocate.
pub(crate) async fn seed_allocated_reservation(
    state: &AppState,
    match_id: &str,
    tournament_id: &str,
    game_id: &str,
) -> (portal_domain::entities::ServerReservation, String) {
    let event_token = "cgm_test_event_token".to_string();
    let match_id: TournamentMatchId = match_id.parse().unwrap();
    let reservation = state
        .server_reservation_repo
        .create_pending(CreateServerReservation {
            id: ServerReservationId::new(),
            match_id,
            kind: portal_core::types::ReservationKind::Match,
            connect_password: "pw12345678".into(),
            gotv_password: Some("gotv123456".into()),
            config_token_hash: hash_token("cgm_test_config_token"),
            event_token_hash: hash_token(&event_token),
            config_token_expires_at: Utc::now() + Duration::minutes(15),
        })
        .await
        .unwrap();
    let (reservation, _server) = state
        .server_reservation_repo
        .allocate(
            reservation.id,
            game_id.parse().unwrap(),
            tournament_id.parse().unwrap(),
            None,
            Utc::now() - Duration::seconds(90),
            Utc::now(),
            None,
            false,
        )
        .await
        .unwrap()
        .expect("allocation succeeds with a fresh idle server");
    (reservation, event_token)
}

/// Drive the match to `pick_ban` (the state veto completion would leave it
/// in): an admin schedule, then an admin transition. The time is far enough
/// out that nothing opens a check-in window in between.
pub(crate) async fn match_to_pick_ban(app: &TestApp, tournament_id: &str, match_id: &str) {
    let scheduled_at = chrono::Utc::now() + chrono::Duration::days(7);
    let response = app
        .post_json(
            &format!("/v1/admin/tournaments/{tournament_id}/matches/{match_id}/schedule"),
            &json!({ "scheduled_at": scheduled_at.to_rfc3339(), "notes": "test setup" }),
        )
        .await;
    response.assert_status(StatusCode::OK);

    let response = app
        .post_json(
            &format!("/v1/admin/tournaments/{tournament_id}/matches/{match_id}/transition"),
            &json!({ "to_status": "pick_ban", "override_reason": "test setup" }),
        )
        .await;
    response.assert_status(StatusCode::OK);
}

fn event_headers(token: &str) -> (&'static str, String) {
    ("authorization", format!("Bearer {token}"))
}

pub(crate) async fn post_event(
    app: &TestApp,
    token: &str,
    payload: &serde_json::Value,
) -> axum::http::StatusCode {
    let (name, value) = event_headers(token);
    let response = app
        .post_json_with_header("/v1/gameserver/events", payload, name, &value)
        .await;
    response.status
}

#[tokio::test]
async fn test_allocation_predicate_and_exclusivity() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (tournament_id, match_id, _r1, _r2) =
        create_tournament_with_matches(&app, "alloc-pred").await;
    let game_id = get_game_id_str(&app).await;

    // No server at all → allocation returns None, reservation stays pending.
    let reservation = state
        .server_reservation_repo
        .create_pending(CreateServerReservation {
            id: ServerReservationId::new(),
            match_id: match_id.parse().unwrap(),
            kind: portal_core::types::ReservationKind::Match,
            connect_password: "pw".into(),
            gotv_password: None,
            config_token_hash: hash_token("a"),
            event_token_hash: hash_token("b"),
            config_token_expires_at: Utc::now(),
        })
        .await
        .unwrap();
    let allocated = state
        .server_reservation_repo
        .allocate(
            reservation.id,
            game_id.parse().unwrap(),
            tournament_id.parse().unwrap(),
            None,
            Utc::now() - Duration::seconds(90),
            Utc::now(),
            None,
            false,
        )
        .await
        .unwrap();
    assert!(allocated.is_none(), "no server should match");

    // Fresh idle server → allocation succeeds and marks it reserved.
    let server_id = seed_available_server(&state, &game_id, "Alloc box").await;
    let (reservation, server) = state
        .server_reservation_repo
        .allocate(
            reservation.id,
            game_id.parse().unwrap(),
            tournament_id.parse().unwrap(),
            None,
            Utc::now() - Duration::seconds(90),
            Utc::now(),
            None,
            false,
        )
        .await
        .unwrap()
        .expect("fresh idle server allocates");
    assert_eq!(server.id, server_id);
    assert_eq!(reservation.server_id, Some(server_id));

    // The server is now taken: a second match cannot allocate it.
    let (_t2, match2_id, _r3, _r4) = create_tournament_with_matches(&app, "alloc-pred-b").await;
    let reservation2 = state
        .server_reservation_repo
        .create_pending(CreateServerReservation {
            id: ServerReservationId::new(),
            match_id: match2_id.parse().unwrap(),
            kind: portal_core::types::ReservationKind::Match,
            connect_password: "pw".into(),
            gotv_password: None,
            config_token_hash: hash_token("c"),
            event_token_hash: hash_token("d"),
            config_token_expires_at: Utc::now(),
        })
        .await
        .unwrap();
    let allocated2 = state
        .server_reservation_repo
        .allocate(
            reservation2.id,
            game_id.parse().unwrap(),
            tournament_id.parse().unwrap(),
            None,
            Utc::now() - Duration::seconds(90),
            Utc::now(),
            None,
            false,
        )
        .await
        .unwrap();
    assert!(allocated2.is_none(), "busy server must not double-book");
}

#[tokio::test]
async fn test_hard_hold_booking_blocks_allocation() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (tournament_id, match_id, _r1, _r2) =
        create_tournament_with_matches(&app, "alloc-booked").await;
    let game_id = get_game_id_str(&app).await;
    let server_id = seed_available_server(&state, &game_id, "Held box").await;

    // Hard hold (no tournament) covering now.
    let dev_user = "00000000-0000-0000-0000-000000000001".parse().unwrap();
    state
        .game_server_registry
        .create_booking(CreateServerBooking {
            id: portal_core::ids::ServerBookingId::new(),
            server_id,
            tournament_id: None,
            reason: Some("maintenance".into()),
            starts_at: Utc::now() - Duration::hours(1),
            ends_at: Utc::now() + Duration::hours(1),
            created_by: dev_user,
        })
        .await
        .unwrap();

    let reservation = state
        .server_reservation_repo
        .create_pending(CreateServerReservation {
            id: ServerReservationId::new(),
            match_id: match_id.parse().unwrap(),
            kind: portal_core::types::ReservationKind::Match,
            connect_password: "pw".into(),
            gotv_password: None,
            config_token_hash: hash_token("e"),
            event_token_hash: hash_token("f"),
            config_token_expires_at: Utc::now(),
        })
        .await
        .unwrap();
    let allocated = state
        .server_reservation_repo
        .allocate(
            reservation.id,
            game_id.parse().unwrap(),
            tournament_id.parse().unwrap(),
            None,
            Utc::now() - Duration::seconds(90),
            Utc::now(),
            None,
            false,
        )
        .await
        .unwrap();
    assert!(allocated.is_none(), "hard-held server must not allocate");
}

#[tokio::test]
async fn test_event_pipeline_full_series() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (tournament_id, match_id, reg1, _reg2) =
        create_tournament_with_matches(&app, "series-flow").await;
    let _ = &reg1;
    let game_id = get_game_id_str(&app).await;
    seed_available_server(&state, &game_id, "Series box").await;
    match_to_pick_ban(&app, &tournament_id, &match_id).await;

    let (reservation, token) =
        seed_allocated_reservation(&state, &match_id, &tournament_id, &game_id).await;
    state
        .server_reservation_repo
        .set_status(reservation.id, ReservationStatus::Configuring)
        .await
        .unwrap();
    let mid = reservation.matchzy_id;

    // Wrong token → 401; unknown matchid → 404.
    assert_eq!(
        post_event(
            &app,
            "cgm_wrong",
            &json!({"event": "series_start", "matchid": mid})
        )
        .await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post_event(
            &app,
            &token,
            &json!({"event": "series_start", "matchid": 999_999})
        )
        .await,
        StatusCode::NOT_FOUND
    );

    // series_start → ready.
    assert_eq!(
        post_event(
            &app,
            &token,
            &json!({"event": "series_start", "matchid": mid})
        )
        .await,
        StatusCode::OK
    );
    let r = state
        .server_reservation_repo
        .find_by_id(reservation.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.status, ReservationStatus::Ready);

    // going_live → live + match pick_ban → in_progress.
    assert_eq!(
        post_event(
            &app,
            &token,
            &json!({"event": "going_live", "matchid": mid, "map_number": 0})
        )
        .await,
        StatusCode::OK
    );
    let r = state
        .server_reservation_repo
        .find_by_id(reservation.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.status, ReservationStatus::Live);
    let response = app
        .get(&format!(
            "/v1/tournaments/{tournament_id}/matches/{match_id}"
        ))
        .await;
    let body: serde_json::Value = response.json();
    assert_eq!(body["data"]["status"], "in_progress");

    // round_end with §2.2-quirky payload (winner.side "3", leading team).
    let round_end = json!({
        "event": "round_end", "matchid": mid, "map_number": 0, "round_number": 5,
        "reason": 8, "round_time": 0,
        "winner": {"side": "3", "team": "team1"},
        "team1": {"id": reg1, "name": "Player1", "series_score": 0, "score": 3},
        "team2": {"id": "", "name": "Player2", "series_score": 0, "score": 2},
    });
    assert_eq!(post_event(&app, &token, &round_end).await, StatusCode::OK);
    // Replay is a dedupe no-op, still 200.
    assert_eq!(post_event(&app, &token, &round_end).await, StatusCode::OK);

    // map_result + series_end (2-0 for participant 1 in a bo3).
    for map_number in [0, 1] {
        assert_eq!(
            post_event(
                &app,
                &token,
                &json!({
                    "event": "map_result", "matchid": mid, "map_number": map_number,
                    "winner": {"side": "2", "team": "team1"},
                    "team1": {"id": reg1, "name": "Player1", "series_score": map_number, "score": 13},
                    "team2": {"id": "", "name": "Player2", "series_score": 0, "score": 7},
                })
            )
            .await,
            StatusCode::OK
        );
    }
    assert_eq!(
        post_event(
            &app,
            &token,
            &json!({
                "event": "series_end", "matchid": mid,
                "winner": {"side": "2", "team": "team1"},
                "team1_series_score": 2, "team2_series_score": 0,
                "time_until_restore": 10,
            })
        )
        .await,
        StatusCode::OK
    );

    // Reservation completed + server released back to available.
    let r = state
        .server_reservation_repo
        .find_by_id(reservation.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.status, ReservationStatus::Completed);
    let server = state
        .game_server_registry
        .get(r.server_id.unwrap())
        .await
        .unwrap();
    assert_eq!(
        server.status,
        portal_core::types::GameServerStatus::Available
    );
    assert!(server.current_match_id.is_none());

    // A server-sourced claim exists with the §2.2-derived winner: MatchZy
    // team1 maps to the MATCH's participant1 (seeding is random, so resolve
    // it from the match rather than assuming reg1).
    let response = app
        .get(&format!(
            "/v1/tournaments/{tournament_id}/matches/{match_id}"
        ))
        .await;
    let body: serde_json::Value = response.json();
    let participant1 = body["data"]["participant1_registration_id"]
        .as_str()
        .unwrap()
        .to_string();
    let response = app
        .get_auth(&format!("/v1/matches/{match_id}/result"))
        .await;
    response.assert_status(StatusCode::OK);
    let body: serde_json::Value = response.json();
    assert_eq!(body["data"]["source"], "server");
    assert_eq!(body["data"]["claimed_winner_registration_id"], participant1);
    assert_eq!(body["data"]["claimed_participant1_score"], 2);
    assert_eq!(body["data"]["claimed_participant2_score"], 0);
    assert!(body["data"]["submitted_by_registration_id"].is_null());

    // The server's claim moves the match to `awaiting_result`, like a
    // captain's would, so both teams are asked to confirm or dispute.
    let status: String =
        sqlx::query_scalar("SELECT status FROM tournament_matches WHERE id = $1::uuid")
            .bind(&match_id)
            .fetch_one(app.pool())
            .await
            .unwrap();
    assert_eq!(status, "awaiting_result");

    // Late events after completion are acknowledged and ignored.
    assert_eq!(
        post_event(
            &app,
            &token,
            &json!({"event": "round_end", "matchid": mid, "map_number": 1, "round_number": 30})
        )
        .await,
        StatusCode::OK
    );
}

/// Count stored events of one type for a reservation.
async fn stored_events(app: &TestApp, reservation: ServerReservationId, event_type: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM server_events WHERE reservation_id = $1 AND event_type = $2",
    )
    .bind(reservation.as_uuid())
    .bind(event_type)
    .fetch_one(app.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn test_distinct_events_in_one_round_are_all_kept() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (tournament_id, match_id, _reg1, _reg2) =
        create_tournament_with_matches(&app, "event-dedupe").await;
    let game_id = get_game_id_str(&app).await;
    seed_available_server(&state, &game_id, "Dedupe box").await;
    match_to_pick_ban(&app, &tournament_id, &match_id).await;
    let (reservation, token) =
        seed_allocated_reservation(&state, &match_id, &tournament_id, &game_id).await;
    state
        .server_reservation_repo
        .set_status(reservation.id, ReservationStatus::Live)
        .await
        .unwrap();
    let mid = reservation.matchzy_id;

    // Three different kills in the same round: all kept.
    let kill = |victim: &str| {
        json!({
            "event": "player_death", "matchid": mid, "map_number": 0, "round_number": 4,
            "round_time": 30_000, "weapon": {"name": "ak47"},
            "player": {"steamid": victim, "name": victim, "side": "ct"},
            "attacker": {"steamid": "7656", "name": "a", "side": "t"},
        })
    };
    for victim in ["v1", "v2", "v3"] {
        assert_eq!(
            post_event(&app, &token, &kill(victim)).await,
            StatusCode::OK
        );
    }
    // A byte-identical replay of one of them is still a no-op.
    assert_eq!(post_event(&app, &token, &kill("v2")).await, StatusCode::OK);
    assert_eq!(stored_events(&app, reservation.id, "player_death").await, 3);

    // Disconnects carry no map or round: two players, two rows.
    for steamid in ["d1", "d2"] {
        let disconnect = json!({
            "event": "player_disconnect", "matchid": mid,
            "player": {"steamid": steamid, "name": steamid},
        });
        assert_eq!(post_event(&app, &token, &disconnect).await, StatusCode::OK);
    }
    assert_eq!(
        stored_events(&app, reservation.id, "player_disconnect").await,
        2
    );

    // Lifecycle events keep one row per slot even if the payload differs.
    let round_end = |reason: i64| {
        json!({
            "event": "round_end", "matchid": mid, "map_number": 0, "round_number": 4,
            "reason": reason, "round_time": 0,
            "winner": {"side": "3", "team": "team1"},
            "team1": {"id": "", "name": "A", "series_score": 0, "score": 3},
            "team2": {"id": "", "name": "B", "series_score": 0, "score": 1},
        })
    };
    assert_eq!(
        post_event(&app, &token, &round_end(8)).await,
        StatusCode::OK
    );
    assert_eq!(
        post_event(&app, &token, &round_end(9)).await,
        StatusCode::OK
    );
    assert_eq!(stored_events(&app, reservation.id, "round_end").await, 1);
}

#[tokio::test]
async fn test_connect_info_gating() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (tournament_id, match_id, _r1, _r2) =
        create_tournament_with_matches(&app, "connect-gate").await;
    let game_id = get_game_id_str(&app).await;
    seed_available_server(&state, &game_id, "Gate box").await;

    // No reservation yet → 404.
    let response = app
        .get_auth(&format!("/v1/matches/{match_id}/server"))
        .await;
    response.assert_status(StatusCode::NOT_FOUND);

    let (reservation, _token) =
        seed_allocated_reservation(&state, &match_id, &tournament_id, &game_id).await;

    // Reserved-but-not-ready: no connect info even for admins.
    let response = app
        .get_auth(&format!("/v1/matches/{match_id}/server"))
        .await;
    response.assert_status(StatusCode::OK);
    let body: serde_json::Value = response.json();
    assert_eq!(body["data"]["status"], "pending");
    assert!(body["data"]["connect_password"].is_null());

    // Ready: the admin (dev-token) view carries the password.
    state
        .server_reservation_repo
        .set_status(reservation.id, ReservationStatus::Ready)
        .await
        .unwrap();
    let response = app
        .get_auth(&format!("/v1/matches/{match_id}/server"))
        .await;
    let body: serde_json::Value = response.json();
    assert_eq!(body["data"]["status"], "ready");
    assert_eq!(body["data"]["connect_password"], "pw12345678");
    assert_eq!(body["data"]["ip_address"], "203.0.113.50");
    assert_eq!(body["data"]["is_participant"], true);

    // Unauthenticated → 401.
    let response = app.get(&format!("/v1/matches/{match_id}/server")).await;
    response.assert_status(StatusCode::UNAUTHORIZED);
}

/// The `games` seed for TestApp registers cs2; resolve its UUID.
pub(crate) async fn get_game_id_str(app: &TestApp) -> String {
    portal_test::helpers::get_game_id(app.pool(), "cs2")
        .await
        .to_string()
}

// =============================================================================
// Phase 4: demo upload, backups, substitutions, console passthrough
// =============================================================================

#[tokio::test]
async fn test_demo_upload_auth_catalog_and_link() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (tournament_id, match_id, _r1, _r2) =
        create_tournament_with_matches(&app, "demo-upload").await;
    let game_id = get_game_id_str(&app).await;
    let server_id = seed_available_server(&state, &game_id, "Demo box").await;
    let (reservation, _token) =
        seed_allocated_reservation(&state, &match_id, &tournament_id, &game_id).await;

    // Server-scoped demo token (normally minted at enrollment).
    let demo_token = "cgm_demo_token_test";
    state
        .game_server_registry
        .set_demo_token(server_id, &hash_token(demo_token))
        .await
        .unwrap();

    // Bad token → 401.
    let status = app
        .post_bytes_with_headers(
            "/v1/gameserver/demos",
            b"DEMOBYTES".to_vec(),
            &[
                ("authorization", "Bearer cgm_wrong"),
                ("matchzy-filename", "test_demo.dem"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Good token → stored, cataloged, linked with game_number 1.
    let status = app
        .post_bytes_with_headers(
            "/v1/gameserver/demos",
            b"DEMOBYTES".to_vec(),
            &[
                ("authorization", &format!("Bearer {demo_token}")),
                ("matchzy-filename", "series_map1.dem"),
                ("matchzy-matchid", &reservation.matchzy_id.to_string()),
                ("matchzy-mapnumber", "0"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (count,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM demos d JOIN demo_match_links l ON l.demo_id = d.id \
         WHERE d.file_name = 'series_map1.dem' AND l.match_id = $1::uuid \
         AND l.game_number = 1 AND l.link_type = 'auto_matched'",
    )
    .bind(&match_id)
    .fetch_one(app.pool())
    .await
    .unwrap();
    assert_eq!(count, 1, "demo cataloged and auto-linked");

    // The object is named after MatchZy's file name. demo-stats publishes
    // stats under the object's basename and the scanner looks them up by
    // `file_name`; with a UUID key the two never met and the demo sat at
    // `pending` forever.
    let mid = reservation.matchzy_id;
    let keys: Vec<(String,)> =
        sqlx::query_as("SELECT s3_key FROM demos WHERE file_name = 'series_map1.dem'")
            .fetch_all(app.pool())
            .await
            .unwrap();
    assert_eq!(
        keys,
        vec![(format!("matchzy/{mid}/{server_id}/series_map1.dem"),)],
        "object key ends in the cataloged file name"
    );

    // A replayed upload (same file) lands on the same object and the same
    // demo row — no duplicate for the scanner to chase.
    let status = app
        .post_bytes_with_headers(
            "/v1/gameserver/demos",
            b"DEMOBYTES".to_vec(),
            &[
                ("authorization", &format!("Bearer {demo_token}")),
                ("matchzy-filename", "series_map1.dem"),
                ("matchzy-matchid", &mid.to_string()),
                ("matchzy-mapnumber", "0"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (rows,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM demos WHERE file_name = 'series_map1.dem'")
            .fetch_one(app.pool())
            .await
            .unwrap();
    assert_eq!(rows, 1, "replay reuses the demo row");

    // A path in the header cannot escape the prefix.
    let status = app
        .post_bytes_with_headers(
            "/v1/gameserver/demos",
            b"DEMOBYTES".to_vec(),
            &[
                ("authorization", &format!("Bearer {demo_token}")),
                ("matchzy-filename", "../../etc/evil name.dem"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (key,): (String,) =
        sqlx::query_as("SELECT s3_key FROM demos WHERE file_name = 'evilname.dem'")
            .fetch_one(app.pool())
            .await
            .unwrap();
    assert_eq!(key, format!("matchzy/unmatched/{server_id}/evilname.dem"));

    // Empty body → 400.
    let status = app
        .post_bytes_with_headers(
            "/v1/gameserver/demos",
            Vec::new(),
            &[
                ("authorization", &format!("Bearer {demo_token}")),
                ("matchzy-filename", "empty.dem"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_backup_ingest_and_serving() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (tournament_id, match_id, _r1, _r2) =
        create_tournament_with_matches(&app, "backup-flow").await;
    let game_id = get_game_id_str(&app).await;
    seed_available_server(&state, &game_id, "Backup box").await;
    let (reservation, event_token) =
        seed_allocated_reservation(&state, &match_id, &tournament_id, &game_id).await;
    let mid = reservation.matchzy_id;

    // Ingest a round backup with the event token.
    let status = app
        .post_bytes_with_headers(
            "/v1/gameserver/backups",
            br#"{"round": 5}"#.to_vec(),
            &[
                ("authorization", &format!("Bearer {event_token}")),
                ("matchzy-filename", &format!("matchzy_{mid}_0_round05.json")),
                ("matchzy-matchid", &mid.to_string()),
                ("matchzy-mapnumber", "0"),
                ("matchzy-roundnumber", "5"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // Serve it back with the config token (the restore path's fetch).
    let response = app
        .get_with_bearer(
            &format!("/v1/gameserver/backups/{mid}/matchzy_{mid}_0_round05.json"),
            "cgm_test_config_token",
        )
        .await;
    response.assert_status(StatusCode::OK);

    // Restore with no agent connected → conflict, surfaced as an error.
    let response = app
        .post_json(
            &format!("/v1/matches/{match_id}/server/restore"),
            &json!({}),
        )
        .await;
    response.assert_status(StatusCode::CONFLICT);
}

#[tokio::test]
async fn test_substitution_validation_and_options() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (tournament_id, match_id, _r1, _r2) =
        create_tournament_with_matches(&app, "subs-flow").await;
    let game_id = get_game_id_str(&app).await;
    seed_available_server(&state, &game_id, "Subs box").await;

    // No reservation yet → clear error.
    let response = app
        .post_json(
            &format!("/v1/matches/{match_id}/substitutions"),
            &json!({ "player_out_id": uuid::Uuid::now_v7().to_string() }),
        )
        .await;
    response.assert_status(StatusCode::BAD_REQUEST);

    let (reservation, _token) =
        seed_allocated_reservation(&state, &match_id, &tournament_id, &game_id).await;
    state
        .server_reservation_repo
        .set_status(reservation.id, ReservationStatus::Ready)
        .await
        .unwrap();

    // Options endpoint lists both solo participants as active players.
    let response = app
        .get_auth(&format!("/v1/matches/{match_id}/substitutions/options"))
        .await;
    response.assert_status(StatusCode::OK);
    let body: serde_json::Value = response.json();
    let sides = body["data"].as_array().unwrap();
    assert_eq!(sides.len(), 2);
    assert_eq!(sides[0]["active"].as_array().unwrap().len(), 1);

    // Unknown outgoing player → rejected with an actionable message.
    let response = app
        .post_json(
            &format!("/v1/matches/{match_id}/substitutions"),
            &json!({ "player_out_id": uuid::Uuid::now_v7().to_string() }),
        )
        .await;
    response.assert_status(StatusCode::BAD_REQUEST);
    let body: serde_json::Value = response.json();
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("effective roster"),
        "got: {}",
        body["detail"]
    );
}

#[tokio::test]
async fn test_console_passthrough_requires_agent_and_permission() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let game_id = get_game_id_str(&app).await;
    let server_id = seed_available_server(&state, &game_id, "Cmd box").await;

    // No auth → 401.
    let response = app
        .post_json_no_auth(
            &format!("/v1/admin/game-servers/{server_id}/command"),
            &json!({ "command": "css_pause" }),
        )
        .await;
    response.assert_status(StatusCode::UNAUTHORIZED);

    // Admin, but no agent connected → conflict.
    let response = app
        .post_json(
            &format!("/v1/admin/game-servers/{server_id}/command"),
            &json!({ "command": "css_pause" }),
        )
        .await;
    response.assert_status(StatusCode::CONFLICT);
}

/// Workshop + engine-renamed maps must reach MatchZy as tokens it can act
/// on (workshop item id / engine name), while every portal-side record
/// (match game rows) keeps the portal map id.
#[tokio::test]
async fn test_workshop_maps_emit_matchzy_tokens_in_config() {
    use portal_domain::repositories::TournamentMatchGameRepository;
    use portal_domain::repositories::TournamentMatchRepository;

    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (tournament_id, match_id, reg1, reg2) =
        create_tournament_with_matches(&app, "ws-tokens").await;
    let game_id = get_game_id_str(&app).await;
    seed_available_server(&state, &game_id, "Workshop box").await;

    // Grant games admin to the dev user (map catalog writes).
    let dev_user_id = uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
    let role_row = sqlx::query("SELECT id FROM roles WHERE name = 'platform_admin'")
        .fetch_one(app.pool())
        .await
        .expect("platform_admin role exists");
    let role_id: uuid::Uuid = sqlx::Row::get(&role_row, "id");
    sqlx::query("INSERT INTO user_roles (user_id, role_id) VALUES ($1, $2) ON CONFLICT DO NOTHING")
        .bind(dev_user_id)
        .bind(role_id)
        .execute(app.pool())
        .await
        .unwrap();

    // Catalog: a workshop map (URL-form external id) and an engine-renamed
    // stock-alike map.
    let response = app
        .post_json(
            &format!("/v1/games/{game_id}/maps/catalog"),
            &json!({
                "id": "de_cache_ws",
                "display_name": "Cache (Workshop)",
                "game_modes": ["competitive"],
                "engine_name": "de_cache",
                "external_id": "https://steamcommunity.com/sharedfiles/filedetails/?id=3437809122",
                "external_url": "https://steamcommunity.com/sharedfiles/filedetails/?id=3437809122"
            }),
        )
        .await;
    response.assert_status(StatusCode::OK);
    let response = app
        .post_json(
            &format!("/v1/games/{game_id}/maps/catalog"),
            &json!({
                "id": "mirage_renamed",
                "display_name": "Mirage (Renamed)",
                "game_modes": ["competitive"],
                "engine_name": "de_mirage"
            }),
        )
        .await;
    response.assert_status(StatusCode::OK);

    // Tournament pool in play order; bo3 match takes the first three.
    let response = app
        .put_json(
            &format!("/v1/tournaments/{tournament_id}/map-pool"),
            &json!({ "map_ids": ["de_cache_ws", "mirage_renamed", "de_nuke"] }),
        )
        .await;
    response.assert_status(StatusCode::OK);

    // Both solo participants need linked Steam IDs for the roster.
    for (i, reg) in [&reg1, &reg2].into_iter().enumerate() {
        sqlx::query(
            "UPDATE players SET steam_id = $1 WHERE id = \
             (SELECT player_id FROM tournament_registrations WHERE id = $2)",
        )
        .bind(format!("7656119800000000{i}"))
        .bind(uuid::Uuid::parse_str(reg).unwrap())
        .execute(app.pool())
        .await
        .unwrap();
    }

    let (reservation, _token) =
        seed_allocated_reservation(&state, &match_id, &tournament_id, &game_id).await;
    let match_ = state
        .tournament_match_repo
        .find_by_id(match_id.parse().unwrap())
        .await
        .unwrap()
        .expect("match exists");

    let config = portal_api::game_server_flow::build_config(
        &state,
        &match_,
        &reservation,
        "cgm_test_event_token",
    )
    .await
    .expect("config builds");

    // MatchZy sees actionable tokens (the no-veto path takes
    // `maps_required` maps from the pool in listed order)…
    assert_eq!(
        config["num_maps"].as_u64().unwrap(),
        config["maplist"].as_array().unwrap().len() as u64
    );
    assert_eq!(config["maplist"][0], "3437809122");
    assert_eq!(config["maplist"][1], "de_mirage");
    // …no-veto matches knife for sides on every map…
    assert_eq!(config["map_sides"][0], "knife");
    // …and the workshop download buffer is applied.
    assert_eq!(config["cvars"]["mp_match_restart_delay"], "45");

    // Portal-side game rows keep the PORTAL map ids — events pair by map
    // number, stats/UI resolve names through the catalog.
    let game1 = state
        .tournament_match_game_repo
        .find_by_number(match_.id, 1)
        .await
        .unwrap()
        .expect("game row 1 materialized");
    assert_eq!(game1.map_id.as_deref(), Some("de_cache_ws"));
}

/// A tournament that has not opted in to game servers gets no `going_live`
/// event, so veto completion itself must start the match — otherwise it sits
/// in `pick_ban` and nobody can report a result.
#[tokio::test]
async fn test_veto_completion_starts_match_without_game_server() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (tournament_id, match_id, _reg1, _reg2) =
        create_tournament_with_matches(&app, "veto-no-server").await;
    match_to_pick_ban(&app, &tournament_id, &match_id).await;

    portal_api::game_server_flow::on_veto_completed(&state, match_id.parse().unwrap()).await;

    let status: String =
        sqlx::query_scalar("SELECT status FROM tournament_matches WHERE id = $1::uuid")
            .bind(&match_id)
            .fetch_one(app.pool())
            .await
            .unwrap();
    assert_eq!(status, "in_progress");

    // No reservation was created for a tournament that is not opted in.
    let reservations: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM server_reservations WHERE match_id = $1::uuid")
            .bind(&match_id)
            .fetch_one(app.pool())
            .await
            .unwrap();
    assert_eq!(reservations, 0);
}

/// Only `series_end` used to release a server. A match that ends any other
/// way (forfeit, no-show, cancel) kept its reservation live, and with one
/// server every later match queued behind it forever.
#[tokio::test]
async fn test_pass_releases_server_of_a_forfeited_match() {
    let app = TestApp::new().await;
    let mut state = state_for(&app).await;
    state.gameserver_enabled = true;
    let (tournament_id, match_id, _reg1, _reg2) =
        create_tournament_with_matches(&app, "forfeit-release").await;
    let game_id = get_game_id_str(&app).await;
    let server_id = seed_available_server(&state, &game_id, "Forfeit box").await;
    match_to_pick_ban(&app, &tournament_id, &match_id).await;
    let (reservation, _token) =
        seed_allocated_reservation(&state, &match_id, &tournament_id, &game_id).await;

    // A live match keeps its server: the pass must not touch it.
    portal_api::game_server_flow::run_reservation_pass(&state).await;
    assert!(
        state
            .server_reservation_repo
            .find_live_by_match(match_id.parse().unwrap())
            .await
            .unwrap()
            .is_some(),
        "a match still being played must keep its reservation"
    );

    sqlx::query("UPDATE tournament_matches SET status = 'forfeit' WHERE id = $1::uuid")
        .bind(&match_id)
        .execute(app.pool())
        .await
        .unwrap();

    let summary = portal_api::game_server_flow::run_reservation_pass(&state).await;
    assert_eq!(summary.released_finished, 1);

    let after = state
        .server_reservation_repo
        .find_by_id(reservation.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.status, ReservationStatus::Cancelled);
    let server_status: String = sqlx::query_scalar("SELECT status FROM game_servers WHERE id = $1")
        .bind(server_id.as_uuid())
        .fetch_one(app.pool())
        .await
        .unwrap();
    assert_eq!(server_status, "available");
}

/// Play a match up to `in_progress` on a seeded server; returns the
/// reservation's MatchZy id and event token, and participant 1's registration.
async fn live_series(
    app: &TestApp,
    state: &AppState,
    slug: &str,
) -> (String, String, i64, String, String) {
    let (tournament_id, match_id, _reg1, _reg2) = create_tournament_with_matches(app, slug).await;
    let game_id = get_game_id_str(app).await;
    seed_available_server(state, &game_id, "Reconcile box").await;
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
    let body: serde_json::Value = app
        .get(&format!(
            "/v1/tournaments/{tournament_id}/matches/{match_id}"
        ))
        .await
        .json();
    let p1 = body["data"]["participant1_registration_id"]
        .as_str()
        .unwrap()
        .to_string();
    (tournament_id, match_id, mid, token, p1)
}

async fn team_reports(app: &TestApp, match_id: &str, winner: &str, s1: i32, s2: i32) -> String {
    let response = app
        .post_json(
            &format!("/v1/matches/{match_id}/result"),
            &json!({
                "claimed_winner_registration_id": winner,
                "participant1_score": s1,
                "participant2_score": s2,
                "game_results": [],
                "evidence_ids": []
            }),
        )
        .await;
    response.assert_status(StatusCode::CREATED);
    response.json::<serde_json::Value>()["data"]["claim"]["id"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn series_end(app: &TestApp, token: &str, mid: i64, s1: i64, s2: i64) {
    assert_eq!(
        post_event(
            app,
            token,
            &json!({
                "event": "series_end", "matchid": mid,
                "winner": {"side": "2", "team": if s1 > s2 { "team1" } else { "team2" }},
                "team1_series_score": s1, "team2_series_score": s2,
                "time_until_restore": 10,
            })
        )
        .await,
        StatusCode::OK
    );
}

/// The game server agreeing with a team's report confirms it: the server is
/// the second witness the opponent would otherwise have had to be.
#[tokio::test]
async fn test_server_result_confirms_an_agreeing_team_report() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (_t, match_id, mid, token, p1) = live_series(&app, &state, "reconcile-agree").await;

    let claim_id = team_reports(&app, &match_id, &p1, 2, 0).await;
    series_end(&app, &token, mid, 2, 0).await;

    // No second claim; the team's is due now and the next pass confirms it.
    let claims: Vec<(String, String)> =
        sqlx::query_as("SELECT id::text, source FROM result_claims WHERE match_id = $1::uuid")
            .bind(&match_id)
            .fetch_all(app.pool())
            .await
            .unwrap();
    assert_eq!(claims, vec![(claim_id.clone(), "participant".to_string())]);

    portal_api::background::run_lifecycle_pass(
        &state,
        &portal_api::background::LifecycleConfig::from_env(),
        false,
    )
    .await;
    let (claim_status, match_status): (String, String) = sqlx::query_as(
        "SELECT c.status, m.status FROM result_claims c \
         JOIN tournament_matches m ON m.id = c.match_id WHERE c.id = $1::uuid",
    )
    .bind(&claim_id)
    .fetch_one(app.pool())
    .await
    .unwrap();
    assert_eq!(
        (claim_status.as_str(), match_status.as_str()),
        ("confirmed", "completed")
    );
}

/// A game server result that disagrees with a team's report replaces it, so
/// the wrong report cannot confirm unchecked; both scores are on record.
#[tokio::test]
async fn test_server_result_replaces_a_disagreeing_team_report() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (_t, match_id, mid, token, p1) = live_series(&app, &state, "reconcile-disagree").await;

    let team_claim = team_reports(&app, &match_id, &p1, 2, 0).await;
    series_end(&app, &token, mid, 2, 1).await;

    let (status,): (String,) =
        sqlx::query_as("SELECT status FROM result_claims WHERE id = $1::uuid")
            .bind(&team_claim)
            .fetch_one(app.pool())
            .await
            .unwrap();
    assert_eq!(status, "superseded");

    let body: serde_json::Value = app
        .get_auth(&format!("/v1/matches/{match_id}/result"))
        .await
        .json();
    assert_eq!(body["data"]["source"], "server");
    assert_eq!(body["data"]["status"], "pending");
    assert_eq!(body["data"]["claimed_participant1_score"], 2);
    assert_eq!(body["data"]["claimed_participant2_score"], 1);
    let notes = body["data"]["submitter_notes"].as_str().unwrap_or_default();
    assert!(notes.contains("report of 2-0"), "{notes}");
}

/// A series that ends while the match never left pick/ban (its going_live
/// event was lost) still records the result instead of dropping it.
#[tokio::test]
async fn test_server_result_after_a_lost_going_live_is_recorded() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (tournament_id, match_id, _reg1, _reg2) =
        create_tournament_with_matches(&app, "reconcile-no-live").await;
    let game_id = get_game_id_str(&app).await;
    seed_available_server(&state, &game_id, "Lost live box").await;
    match_to_pick_ban(&app, &tournament_id, &match_id).await;
    let (reservation, token) =
        seed_allocated_reservation(&state, &match_id, &tournament_id, &game_id).await;

    series_end(&app, &token, reservation.matchzy_id, 0, 2).await;

    let status: String =
        sqlx::query_scalar("SELECT status FROM tournament_matches WHERE id = $1::uuid")
            .bind(&match_id)
            .fetch_one(app.pool())
            .await
            .unwrap();
    assert_eq!(status, "awaiting_result");
    let body: serde_json::Value = app
        .get_auth(&format!("/v1/matches/{match_id}/result"))
        .await
        .json();
    assert_eq!(body["data"]["source"], "server");
}

/// A series result the match could not take is shown to admins instead of
/// vanishing into the log.
#[tokio::test]
async fn test_a_dropped_server_result_shows_in_diagnostics() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (tournament_id, match_id, mid, token, _p1) =
        live_series(&app, &state, "reconcile-dropped").await;
    sqlx::query("UPDATE tournament_matches SET status = 'cancelled' WHERE id = $1::uuid")
        .bind(&match_id)
        .execute(app.pool())
        .await
        .unwrap();

    series_end(&app, &token, mid, 2, 1).await;

    let body: serde_json::Value = app
        .get_auth(&format!(
            "/v1/admin/tournaments/{tournament_id}/matches/{match_id}/diagnostics"
        ))
        .await
        .json();
    let problems = body["data"]["problems"].as_array().unwrap();
    let dropped = problems
        .iter()
        .find(|p| p["code"] == "server_result_dropped")
        .unwrap_or_else(|| panic!("{body}"));
    assert_eq!(dropped["suggested_action"], "set_result");
    assert!(dropped["message"].as_str().unwrap().contains("2-1"));
}

/// MatchZy may fetch the config before the agent has answered the load
/// command (the reservation is still `pending` on its server); that fetch
/// must be served, not refused until a re-drive two minutes later.
#[tokio::test]
async fn test_config_is_served_before_the_load_is_acknowledged() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (tournament_id, match_id, _r1, _r2) =
        create_tournament_with_matches(&app, "config-race").await;
    let game_id = get_game_id_str(&app).await;
    seed_available_server(&state, &game_id, "Race box").await;
    let (reservation, _token) =
        seed_allocated_reservation(&state, &match_id, &tournament_id, &game_id).await;
    assert_eq!(reservation.status, ReservationStatus::Pending);
    state
        .server_reservation_repo
        .store_config(reservation.id, &json!({"matchid": reservation.matchzy_id}))
        .await
        .unwrap();

    let response = app
        .get_with_bearer(
            &format!("/v1/gameserver/match-config/{}", reservation.matchzy_id),
            "cgm_test_config_token",
        )
        .await;
    response.assert_status(StatusCode::OK);
}

/// A reservation stuck in `configuring` whose server already shows the match
/// loaded is adopted (its series_start was lost) rather than reloaded, which
/// would reset a warmup; one whose server shows nothing is re-driven only a
/// bounded number of times, then failed with a reason.
#[tokio::test]
async fn test_stuck_load_is_adopted_or_given_up_not_reloaded_for_ever() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (tournament_id, match_id, _r1, _r2) =
        create_tournament_with_matches(&app, "stuck-load").await;
    let game_id = get_game_id_str(&app).await;
    let server_id = seed_available_server(&state, &game_id, "Stuck box").await;
    let (reservation, _token) =
        seed_allocated_reservation(&state, &match_id, &tournament_id, &game_id).await;
    let stale = |id: ServerReservationId| {
        sqlx::query(
            "UPDATE server_reservations SET status = 'configuring', \
             updated_at = NOW() - INTERVAL '10 minutes' WHERE id = $1",
        )
        .bind(id.as_uuid())
        .execute(app.pool())
    };

    // The server reports warmup with our match: adopted as ready.
    stale(reservation.id).await.unwrap();
    sqlx::query(
        "UPDATE game_servers SET last_gamestate = 'warmup', last_heartbeat_at = NOW() \
         WHERE id = $1",
    )
    .bind(server_id.as_uuid())
    .execute(app.pool())
    .await
    .unwrap();
    portal_api::game_server_flow::run_reservation_pass(&state).await;
    let r = state
        .server_reservation_repo
        .find_by_id(reservation.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.status, ReservationStatus::Ready);

    // The server shows nothing loaded and the retries are used up: failed,
    // with a reason, instead of another reload.
    sqlx::query(
        "UPDATE game_servers SET last_gamestate = 'none', last_heartbeat_at = NOW() \
         WHERE id = $1",
    )
    .bind(server_id.as_uuid())
    .execute(app.pool())
    .await
    .unwrap();
    stale(reservation.id).await.unwrap();
    sqlx::query("UPDATE server_reservations SET retry_count = 3 WHERE id = $1")
        .bind(reservation.id.as_uuid())
        .execute(app.pool())
        .await
        .unwrap();
    portal_api::game_server_flow::run_reservation_pass(&state).await;
    let r = state
        .server_reservation_repo
        .find_by_id(reservation.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.status, ReservationStatus::Failed);
    assert!(
        r.failure_reason
            .as_deref()
            .is_some_and(|f| f.contains("did not confirm loading")),
        "{:?}",
        r.failure_reason
    );
}

/// An idle heartbeat from a server that still holds one of our reservations
/// must not make it available for allocation again.
#[tokio::test]
async fn test_idle_heartbeat_keeps_a_reserved_server_busy() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let game_id = get_game_id_str(&app).await;
    let server_id = seed_available_server(&state, &game_id, "Idle box").await;
    let heartbeat = || HeartbeatUpdate {
        agent_version: "0.3.0".into(),
        rcon_ok: true,
        gamestate: Some(AgentGamestate::None),
        reported_matchzy_id: None,
        last_map: None,
        last_player_count: Some(0),
        status_output: None,
    };
    let server = state
        .game_server_registry
        .record_heartbeat(server_id, heartbeat(), true)
        .await
        .unwrap();
    assert_eq!(
        server.status,
        portal_core::types::GameServerStatus::Reserved
    );
    let server = state
        .game_server_registry
        .record_heartbeat(server_id, heartbeat(), false)
        .await
        .unwrap();
    assert_eq!(
        server.status,
        portal_core::types::GameServerStatus::Available
    );
}
