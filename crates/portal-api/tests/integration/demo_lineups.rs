//! Demo-derived lineups for every season.
//!
//! The lineup of who actually played is built from a match's demos whatever
//! the season's `lineup_required`; only the enforcement of the lineup rules
//! stays opt-in. These tests cover the three ways a lineup gets built (on
//! link, when a linked demo is parsed, and by the lifecycle backfill), the
//! admin rebuild, and the `lineups_missing` diagnosis.

use crate::common::TestApp;
use crate::tournaments::{
    create_tournament_with_matches, create_tournament_with_matches_and_opponent,
};
use axum::http::StatusCode;
use portal_api::background::{LifecycleConfig, run_lifecycle_pass};
use portal_api::state::AppState;
use portal_test::prelude::*;
use serde_json::{Value, json};
use uuid::Uuid;

const DEV_PLAYER_ID: &str = "00000000-0000-0000-0000-000000000001";

async fn state_for(app: &TestApp) -> AppState {
    AppState::new(app.pool().clone(), "test-jwt-secret").await
}

fn test_config() -> LifecycleConfig {
    LifecycleConfig {
        tick_interval: std::time::Duration::from_secs(30),
        check_in_lead: chrono::Duration::minutes(15),
        check_in_grace: chrono::Duration::minutes(20),
        evidence_stale_max_age: chrono::Duration::hours(24),
        evidence_sweep_every: 20,
        saga_stuck_after: chrono::Duration::minutes(10),
        batch_limit: 100,
        veto_coin_flip_grace: chrono::Duration::seconds(15),
    }
}

/// The match's (participant 1, participant 2) registrations. Seeding is
/// random, so these are not necessarily the helper's (reg1, reg2).
async fn sides(app: &TestApp, match_id: &str) -> (String, String) {
    let (a, b): (Uuid, Uuid) = sqlx::query_as(
        "SELECT participant1_registration_id, participant2_registration_id \
         FROM tournament_matches WHERE id = $1::uuid",
    )
    .bind(match_id)
    .fetch_one(app.pool())
    .await
    .unwrap();
    (a.to_string(), b.to_string())
}

/// The player behind an individual registration.
async fn registration_player(app: &TestApp, reg: &str) -> Uuid {
    sqlx::query_scalar("SELECT player_id FROM tournament_registrations WHERE id = $1::uuid")
        .bind(reg)
        .fetch_one(app.pool())
        .await
        .unwrap()
}

/// A parsed demo whose two players are the two registrations' players, on
/// "TeamA" (side 1) and "TeamB" (side 2). The demo is NOT linked.
async fn parsed_demo(app: &TestApp, file: &str, p1: Uuid, p2: Uuid) -> Uuid {
    let game_id = get_game_id(app.pool(), "cs2").await;
    let demo = DemoBuilder::new()
        .game_id(game_id)
        .file_name(file)
        .cs2_metadata("de_nuke", "TeamA", "TeamB", 13, 4)
        .build_persisted(app.pool())
        .await;
    for (steam, team, pid) in [("7001", "TeamA", p1), ("7002", "TeamB", p2)] {
        sqlx::query(
            "INSERT INTO demo_players (demo_id, steam_id, player_name, team_name, player_id) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(demo.id)
        .bind(steam)
        .bind(format!("p{steam}"))
        .bind(team)
        .bind(pid)
        .execute(app.pool())
        .await
        .unwrap();
    }
    demo.id
}

/// Link a demo the way the game server's upload path leaves it: a row in
/// `demo_match_links` and nothing else.
async fn link_raw(app: &TestApp, demo_id: Uuid, match_id: &str, game_number: i32) {
    sqlx::query(
        "INSERT INTO demo_match_links (demo_id, match_id, game_number, link_type) \
         VALUES ($1, $2::uuid, $3, 'auto_matched')",
    )
    .bind(demo_id)
    .bind(match_id)
    .bind(game_number)
    .execute(app.pool())
    .await
    .unwrap();
}

/// (registration_id, player_id, game_number) of every demo lineup row.
async fn demo_rows(app: &TestApp, match_id: &str) -> Vec<(Uuid, Uuid, Option<i32>)> {
    sqlx::query_as(
        "SELECT ml.registration_id, mlp.player_id, mlp.game_number
         FROM match_lineup_players mlp
         JOIN match_lineups ml ON ml.id = mlp.lineup_id
         WHERE ml.match_id = $1::uuid AND mlp.source = 'demo'
         ORDER BY mlp.game_number, ml.registration_id",
    )
    .bind(match_id)
    .fetch_all(app.pool())
    .await
    .unwrap()
}

async fn lineup_required(app: &TestApp, tournament_id: &str) -> bool {
    sqlx::query_scalar(
        "SELECT COALESCE(ls.lineup_required, false) FROM tournaments t
         LEFT JOIN league_seasons ls ON ls.id = t.season_id WHERE t.id = $1::uuid",
    )
    .bind(tournament_id)
    .fetch_one(app.pool())
    .await
    .unwrap()
}

async fn set_status(app: &TestApp, match_id: &str, status: &str) {
    sqlx::query("UPDATE tournament_matches SET status = $2 WHERE id = $1::uuid")
        .bind(match_id)
        .bind(status)
        .execute(app.pool())
        .await
        .unwrap();
}

fn admin_url(tournament_id: &str, match_id: &str, action: &str) -> String {
    format!("/v1/admin/tournaments/{tournament_id}/matches/{match_id}/{action}")
}

#[tokio::test]
async fn test_linking_a_demo_builds_its_lineup_without_lineup_required() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (tid, mid, _, _) = create_tournament_with_matches(&app, "demo-lineup-link").await;
    let (reg1, reg2) = sides(&app, &mid).await;
    assert!(
        !lineup_required(&app, &tid).await,
        "the season does not opt in"
    );

    let p1 = registration_player(&app, &reg1).await;
    let p2 = registration_player(&app, &reg2).await;
    let demo = parsed_demo(&app, "dl_link.dem", p1, p2).await;

    state
        .demo_service
        .link_to_match(
            portal_core::DemoId::from(demo),
            mid.parse().unwrap(),
            Some(1),
            portal_core::DemoLinkType::Manual,
            None,
        )
        .await
        .expect("link");

    let reg1u = Uuid::parse_str(&reg1).unwrap();
    let reg2u = Uuid::parse_str(&reg2).unwrap();
    let mut expected = vec![(reg1u, p1, Some(1)), (reg2u, p2, Some(1))];
    expected.sort_by_key(|(reg, _, gn)| (*gn, *reg));
    assert_eq!(
        demo_rows(&app, &mid).await,
        expected,
        "each side's player is in its lineup for map 1"
    );
}

/// The 2026-11-28 Jiffz case: a player the demo shows in no live round
/// (`rounds_played = 0`, warmup only) gets no lineup slot for that map; a
/// player whose rounds are unknown (older stats JSON, NULL) still does.
#[tokio::test]
async fn test_warmup_only_player_is_left_out_of_the_lineup() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (_tid, mid, _, _) = create_tournament_with_matches(&app, "demo-lineup-warmup").await;
    let (reg1, reg2) = sides(&app, &mid).await;
    let p1 = registration_player(&app, &reg1).await;
    let p2 = registration_player(&app, &reg2).await;
    let demo = parsed_demo(&app, "dl_warmup_only.dem", p1, p2).await;
    // p2 was only in warmup; p1's row keeps rounds_played NULL (legacy).
    sqlx::query("UPDATE demo_players SET rounds_played = 0 WHERE demo_id = $1 AND player_id = $2")
        .bind(demo)
        .bind(p2)
        .execute(app.pool())
        .await
        .unwrap();

    state
        .demo_service
        .link_to_match(
            portal_core::DemoId::from(demo),
            mid.parse().unwrap(),
            Some(2),
            portal_core::DemoLinkType::Manual,
            None,
        )
        .await
        .expect("link");

    let reg1u = Uuid::parse_str(&reg1).unwrap();
    assert_eq!(
        demo_rows(&app, &mid).await,
        vec![(reg1u, p1, Some(2))],
        "only the player who played a round is in the map-2 lineup"
    );

    // The admin rebuild applies the same rule.
    let (maps, players) = state
        .demo_service
        .rebuild_match_lineups(mid.parse().unwrap())
        .await
        .expect("rebuild");
    assert_eq!((maps, players), (1, 1));
    assert_eq!(demo_rows(&app, &mid).await, vec![(reg1u, p1, Some(2))]);
}

#[tokio::test]
async fn test_parsing_an_already_linked_demo_builds_its_lineup() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (_tid, mid, _, _) = create_tournament_with_matches(&app, "demo-lineup-parse").await;
    let (reg1, reg2) = sides(&app, &mid).await;
    let p1 = registration_player(&app, &reg1).await;
    let p2 = registration_player(&app, &reg2).await;

    // The game server's upload links the demo before it is parsed: no players.
    let game_id = get_game_id(app.pool(), "cs2").await;
    let demo = DemoBuilder::new()
        .game_id(game_id)
        .file_name("dl_parse.dem")
        .build_persisted(app.pool())
        .await;
    link_raw(&app, demo.id, &mid, 2).await;
    assert!(demo_rows(&app, &mid).await.is_empty());

    // The players' Steam IDs resolve them when the stats are saved.
    for (pid, steam) in [
        (p1, 76_561_198_000_000_101_i64),
        (p2, 76_561_198_000_000_102_i64),
    ] {
        sqlx::query("UPDATE players SET steam_id_64 = $2 WHERE id = $1")
            .bind(pid)
            .bind(steam)
            .execute(app.pool())
            .await
            .unwrap();
    }
    let stats = portal_domain::entities::DemoPlayerStats {
        kills: 10,
        deaths: 5,
        assists: 2,
        damage: 1500,
        adr: 90.0,
        headshot_kills: 4,
        hs_percentage: 40.0,
        rounds_played: None,
    };
    state
        .demo_service
        .save_demo_stats(
            portal_core::DemoId::from(demo.id),
            portal_domain::entities::ParsedDemoMetadata {
                map_name: "de_nuke".to_string(),
                match_date: None,
                team1_name: "TeamA".to_string(),
                team2_name: "TeamB".to_string(),
                team1_score: 13,
                team2_score: 4,
                total_rounds: 17,
                duration_seconds: None,
            },
            json!({}),
            vec![
                portal_domain::services::DemoPlayerInput {
                    steam_id: "76561198000000101".to_string(),
                    player_name: "one".to_string(),
                    team_name: Some("TeamA".to_string()),
                    stats: stats.clone(),
                },
                portal_domain::services::DemoPlayerInput {
                    steam_id: "76561198000000102".to_string(),
                    player_name: "two".to_string(),
                    team_name: Some("TeamB".to_string()),
                    stats,
                },
            ],
            false,
        )
        .await
        .expect("save stats");

    let rows = demo_rows(&app, &mid).await;
    assert_eq!(rows.len(), 2, "both players placed: {rows:?}");
    assert!(
        rows.iter().all(|(_, _, gn)| *gn == Some(2)),
        "on map 2: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|(r, p, _)| r.to_string() == reg1 && *p == p1)
    );
    assert!(
        rows.iter()
            .any(|(r, p, _)| r.to_string() == reg2 && *p == p2)
    );
}

#[tokio::test]
async fn test_lifecycle_backfills_missing_demo_lineups_once() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (_tid, mid, _, _) = create_tournament_with_matches(&app, "demo-lineup-backfill").await;
    let (reg1, reg2) = sides(&app, &mid).await;
    let p1 = registration_player(&app, &reg1).await;
    let p2 = registration_player(&app, &reg2).await;
    for gn in [1, 2] {
        let demo = parsed_demo(&app, &format!("dl_backfill_{gn}.dem"), p1, p2).await;
        link_raw(&app, demo, &mid, gn).await;
    }
    assert!(
        demo_rows(&app, &mid).await.is_empty(),
        "linked raw: no lineup yet"
    );

    let summary = run_lifecycle_pass(&state, &test_config(), false).await;
    assert_eq!(summary.errors, 0, "{summary:?}");
    assert!(summary.demo_lineups_backfilled >= 2, "{summary:?}");
    let rows = demo_rows(&app, &mid).await;
    assert_eq!(rows.len(), 4, "two players on each of two maps: {rows:?}");

    // Idempotent: a second pass finds nothing to do for this match.
    let again = state.demo_service.backfill_demo_lineups(100).await.unwrap();
    let rows_after = demo_rows(&app, &mid).await;
    assert_eq!(rows_after, rows, "a second backfill changes nothing");
    assert_eq!(again, 0, "nothing is selected again");
}

#[tokio::test]
async fn test_rebuild_lineups_replaces_rows_and_clears_the_diagnosis() {
    let app = TestApp::new().await;
    let (tid, mid, _, _) = create_tournament_with_matches(&app, "demo-lineup-rebuild").await;
    let (reg1, reg2) = sides(&app, &mid).await;
    let dev = Uuid::parse_str(DEV_PLAYER_ID).unwrap();
    assign_role_to_user(app.pool(), dev, "platform_admin").await;
    let p1 = registration_player(&app, &reg1).await;
    let p2 = registration_player(&app, &reg2).await;
    let demo = parsed_demo(&app, "dl_rebuild.dem", p1, p2).await;
    link_raw(&app, demo, &mid, 1).await;
    set_status(&app, &mid, "completed").await;

    let codes = |body: &Value| -> Vec<String> {
        body["data"]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["code"].as_str().unwrap().to_string())
            .collect()
    };
    let diag = app.get_auth(&admin_url(&tid, &mid, "diagnostics")).await;
    diag.assert_status(StatusCode::OK);
    let body: Value = diag.json();
    assert!(
        codes(&body).contains(&"lineups_missing".to_string()),
        "{body}"
    );
    let problem = body["data"]["problems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["code"] == "lineups_missing")
        .unwrap()
        .clone();
    assert_eq!(problem["suggested_action"], "rebuild_lineups");

    let response = app
        .post_json(
            &admin_url(&tid, &mid, "lineups/rebuild"),
            &json!({ "reason": "show who played" }),
        )
        .await;
    response.assert_status(StatusCode::OK);
    let body: Value = response.json();
    assert_eq!(body["data"]["maps"], 1);
    assert_eq!(body["data"]["players"], 2);
    assert_eq!(demo_rows(&app, &mid).await.len(), 2);

    // A second rebuild replaces rather than duplicates.
    app.post_json(
        &admin_url(&tid, &mid, "lineups/rebuild"),
        &json!({ "reason": "again" }),
    )
    .await
    .assert_status(StatusCode::OK);
    assert_eq!(demo_rows(&app, &mid).await.len(), 2);

    let body: Value = app
        .get_auth(&admin_url(&tid, &mid, "diagnostics"))
        .await
        .json();
    assert!(
        !codes(&body).contains(&"lineups_missing".to_string()),
        "{body}"
    );

    // A reason is required.
    app.post_json(
        &admin_url(&tid, &mid, "lineups/rebuild"),
        &json!({ "reason": "" }),
    )
    .await
    .assert_status(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_rebuild_lineups_is_admin_only() {
    let app = TestApp::new().await;
    let (tid, mid, _, _, player_token) =
        create_tournament_with_matches_and_opponent(&app, "demo-lineup-authz").await;
    app.post_json_with_token(
        &admin_url(&tid, &mid, "lineups/rebuild"),
        &json!({ "reason": "let me" }),
        &player_token,
    )
    .await
    .assert_status(StatusCode::FORBIDDEN);
}

/// Building lineups for every season must not switch on the lineup rules:
/// they stay gated on the season's `lineup_required`.
#[tokio::test]
async fn test_lineup_rules_stay_opt_in() {
    let app = TestApp::new().await;

    let (tid, mid, _reg1, _reg2) = create_tournament_with_matches(&app, "demo-lineup-rules").await;

    let pool = app.pool().clone();
    let eligibility = portal_domain::services::EligibilityService::new(
        portal_domain::services::PlayerGameProfileService::new(std::sync::Arc::new(
            portal_db::PgPlayerGameProfileRepository::new(pool.clone()),
        )),
        std::sync::Arc::new(portal_db::PgPlayerRatingHistoryRepository::new(
            pool.clone(),
        )),
    );
    let enforcer = portal_api::adapters::LineupEnforcer::new(
        std::sync::Arc::new(portal_db::PgMatchLineupRepository::new(pool.clone())),
        std::sync::Arc::new(portal_db::PgTournamentMatchRepository::new(pool.clone())),
        std::sync::Arc::new(portal_db::PgTournamentRepository::new(pool.clone())),
        std::sync::Arc::new(portal_db::PgTournamentRegistrationRepository::new(
            pool.clone(),
        )),
        std::sync::Arc::new(portal_db::PgLeagueTeamMemberRepository::new(pool)),
        eligibility,
    );
    let match_id: portal_core::TournamentMatchId = mid.parse().unwrap();
    assert!(!enforcer.enforced_for_match(match_id).await.unwrap());

    let season = LeagueSeasonBuilder::new()
        .active()
        .slug("dl-rules-season")
        .name("DL Rules Season")
        .build_persisted(app.pool())
        .await;
    sqlx::query("UPDATE league_seasons SET lineup_required = true WHERE id = $1")
        .bind(season.id)
        .execute(app.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE tournaments SET season_id = $2 WHERE id = $1::uuid")
        .bind(&tid)
        .bind(season.id)
        .execute(app.pool())
        .await
        .unwrap();
    assert!(enforcer.enforced_for_match(match_id).await.unwrap());
}
