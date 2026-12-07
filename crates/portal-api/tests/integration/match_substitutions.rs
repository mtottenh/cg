//! Match substitutions (docs/match-substitutions-investigation.md): a
//! captain adds a non-roster player mid-match or before it, the rule blocks
//! (opposing roster, elo cap), `admin_approval`, raw console roster
//! commands, bounded retries, the short-handed ready count, and swaps that
//! wait for a round end.
//!
//! The "server" is a [`FakeAgent`]; the match is a two-team
//! [`TwoTeamMatchFixture`] moved onto the CS2 game with linked Steam IDs.

use crate::common::TestApp;
use crate::common::agent::{FakeAgent, MATCHZY_OK, Script, matchzy_roster_reply, wait_for};
use crate::game_server_flow::post_event;
use axum::http::StatusCode;
use chrono::{Duration, Utc};
use portal_api::state::AppState;
use portal_api::substitution_flow::{self, ApplyTrigger};
use portal_core::ids::{ServerReservationId, TournamentMatchId};
use portal_core::types::ReservationStatus;
use portal_domain::entities::ServerReservation;
use portal_domain::repositories::{
    CreateServerReservation, ServerReservationRepository, TournamentMapPoolRepository,
    TournamentMatchRepository, UpsertTournamentMapPool,
};
use portal_domain::services::game_server::hash_token;
use portal_test::prelude::*;
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

const EVENT_TOKEN: &str = "cgm_sub_event_token";

struct Setup {
    fx: TwoTeamMatchFixture,
    match_id: String,
    /// A registered player on neither team, Steam linked.
    sub: UserFixture,
    sub_steam: String,
}

fn steam_for(n: u64) -> String {
    (76_561_198_000_000_000_u64 + n).to_string()
}

async fn link_steam(app: &TestApp, player_id: Uuid, steam: &str) {
    sqlx::query("UPDATE players SET steam_id = $2, steam_id_64 = $3 WHERE id = $1")
        .bind(player_id)
        .bind(steam)
        .bind(steam.parse::<i64>().unwrap())
        .execute(app.pool())
        .await
        .unwrap();
}

async fn new_user(app: &TestApp, name: &str) -> UserFixture {
    let user = UserBuilder::new()
        .username(name)
        .build_persisted(app.pool())
        .await;
    UserFixture {
        user_id: user.id,
        player_id: user.id,
        token: create_test_token(user.id, user.id, name, TEST_JWT_SECRET),
    }
}

/// Two teams on the CS2 game, every player Steam-linked, a map pool, and
/// `game_server` settings merged with `extra`.
async fn setup(app: &TestApp, state: &AppState, extra: Value) -> Setup {
    let fx = TwoTeamMatchFixture::new(app.pool(), TEST_JWT_SECRET).await;
    let cs2 = get_game_id(app.pool(), "cs2").await;
    let mut settings = json!({ "game_server": { "enabled": true } });
    if let Some(obj) = extra.as_object() {
        for (k, v) in obj {
            if k == "game_server" {
                for (gk, gv) in v.as_object().unwrap() {
                    settings["game_server"][gk] = gv.clone();
                }
            } else {
                settings[k] = v.clone();
            }
        }
    }
    sqlx::query("UPDATE tournaments SET game_id = $2, settings = $3 WHERE id = $1")
        .bind(fx.tournament_id)
        .bind(cs2)
        .bind(&settings)
        .execute(app.pool())
        .await
        .unwrap();
    state
        .tournament_map_pool_repo
        .upsert(UpsertTournamentMapPool {
            tournament_id: fx.tournament_id.into(),
            stage_id: None,
            maps: vec!["de_dust2".into(), "de_mirage".into(), "de_nuke".into()],
            veto_format_id: None,
        })
        .await
        .unwrap();
    for (i, p) in [
        fx.team_a.captain.player_id,
        fx.team_a.member.player_id,
        fx.team_b.captain.player_id,
        fx.team_b.member.player_id,
    ]
    .into_iter()
    .enumerate()
    {
        link_steam(app, p, &steam_for(i as u64 + 1)).await;
    }
    let sub = new_user(app, "kongu_sub").await;
    let sub_steam = steam_for(99);
    link_steam(app, sub.player_id, &sub_steam).await;
    Setup {
        match_id: fx.match_id.to_string(),
        fx,
        sub,
        sub_steam,
    }
}

/// Each test's server gets a region of its own, and `reserve` allocates in
/// it: tests run in parallel against one database, and an unscoped
/// allocation could take another test's idle server.
fn region_of(server_name: &str) -> String {
    let slug: String = server_name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase();
    format!("t-{slug}")
}

async fn create_server(app: &TestApp, name: &str) -> String {
    let game_id = get_game_id(app.pool(), "cs2").await.to_string();
    let response = app
        .post_json(
            "/v1/admin/game-servers",
            &json!({
                "name": name, "game_id": game_id, "ip_address": "203.0.113.30",
                "port": 27015, "region": region_of(name)
            }),
        )
        .await;
    response.assert_status(StatusCode::CREATED);
    let body: Value = response.json();
    body["data"]["id"].as_str().unwrap().to_string()
}

/// Every console line runs; roster edits get MatchZy's success wording.
fn ok_script() -> Script {
    Arc::new(|line: &str| {
        if line == "roster_edit" {
            (true, MATCHZY_OK.to_string())
        } else {
            (true, format!("ran: {line}"))
        }
    })
}

async fn connect_agent(app: &mut TestApp, server_id: &str, script: Script) -> FakeAgent {
    let addr = app.start_server().await;
    let agent = FakeAgent::connect(addr, server_id, script).await;
    agent.heartbeat("none", None).await;
    wait_until_allocatable(app, server_id).await;
    agent
}

/// Wait until the agent is connected and its heartbeat stored: `allocate`
/// needs a fresh heartbeat with no game running, and the heartbeat frame is
/// handled after the connection is registered.
async fn wait_until_allocatable(app: &TestApp, server_id: &str) {
    let uri = format!("/v1/admin/game-servers/{server_id}");
    wait_for(10, || async {
        let body: Value = app.get_auth(&uri).await.json();
        let data = &body["data"];
        (data["agent_connected"] == true
            && data["status"] == "available"
            && data["last_gamestate"] == "none"
            && data["last_heartbeat_at"].is_string())
        .then_some(())
    })
    .await;
}

/// A reservation on the agent's server holding the config the portal would
/// build now, moved to `status`.
async fn reserve(
    state: &AppState,
    s: &Setup,
    server_name: &str,
    status: ReservationStatus,
) -> ServerReservation {
    let match_id: TournamentMatchId = s.match_id.parse().unwrap();
    let game_id = get_game_id(&state.db_pool, "cs2").await;
    let reservation = state
        .server_reservation_repo
        .create_pending(CreateServerReservation {
            id: ServerReservationId::new(),
            match_id,
            kind: portal_core::types::ReservationKind::Match,
            connect_password: "pw98765432".into(),
            gotv_password: None,
            config_token_hash: hash_token("cfg"),
            event_token_hash: hash_token(EVENT_TOKEN),
            config_token_expires_at: Utc::now() + Duration::minutes(15),
        })
        .await
        .unwrap();
    let (reservation, _server) = state
        .server_reservation_repo
        .allocate(
            reservation.id,
            game_id.into(),
            s.fx.tournament_id.into(),
            Some(&region_of(server_name)),
            Utc::now() - Duration::seconds(90),
            Utc::now(),
            None,
            false,
        )
        .await
        .unwrap()
        .expect("the idle server is allocatable");
    let config = config_now(state, s, &reservation).await;
    state
        .server_reservation_repo
        .store_config(reservation.id, &config)
        .await
        .unwrap();
    state
        .server_reservation_repo
        .set_status(reservation.id, status)
        .await
        .unwrap();
    state
        .server_reservation_repo
        .find_by_id(reservation.id)
        .await
        .unwrap()
        .unwrap()
}

/// The config the portal builds from the current effective lists.
async fn config_now(state: &AppState, s: &Setup, reservation: &ServerReservation) -> Value {
    let match_ = state
        .tournament_match_repo
        .find_by_id(s.match_id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    portal_api::game_server_flow::build_config(state, &match_, reservation, EVENT_TOKEN)
        .await
        .expect("config builds")
}

fn team_steams(config: &Value, team: &str) -> Vec<String> {
    config[team]["players"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect()
}

async fn add_sub(app: &TestApp, match_id: &str, body: Value, token: &str) -> (StatusCode, Value) {
    let response = app
        .post_json_with_token(
            &format!("/v1/matches/{match_id}/substitutions"),
            &body,
            token,
        )
        .await;
    let status = response.status;
    (status, response.json())
}

async fn substitution(app: &TestApp, match_id: &str, id: &str) -> Value {
    let body: Value = app
        .get_auth(&format!("/v1/matches/{match_id}/substitutions"))
        .await
        .json();
    body["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == id)
        .cloned()
        .expect("substitution listed")
}

/// Tonight's incident: a captain adds a player from another team mid-match.
/// The agent gets `roster_edit` with only an add, the sub sees the connect
/// details, and every later config (Reload) lists them.
#[tokio::test]
async fn test_captain_adds_non_roster_sub_mid_match() {
    let (mut app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(&app, &state, json!({})).await;
    // The sub is rostered on a third team in the league: still allowed.
    let server_id = create_server(&app, "Sub box").await;
    let agent = connect_agent(&mut app, &server_id, ok_script()).await;
    let reservation = reserve(&state, &s, "Sub box", ReservationStatus::Live).await;
    assert!(
        !team_steams(reservation.match_config.as_ref().unwrap(), "team1").contains(&s.sub_steam)
    );

    // Before: the sub is not a participant.
    let body: Value = app
        .get_with_token(&format!("/v1/matches/{}/server", s.match_id), &s.sub.token)
        .await
        .json();
    assert_eq!(body["data"]["is_participant"], false);

    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": s.sub.player_id }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["kind"], "add");
    assert_eq!(body["data"]["source"], "captain");
    assert_eq!(body["data"]["status"], "applied");
    assert_eq!(body["data"]["player_in_name"], "kongu_sub");
    assert!(body["data"]["player_out_id"].is_null());

    let edits = agent.wait_for_commands("roster_edit", 1).await;
    assert_eq!(edits[0]["args"]["remove"], json!([]));
    assert_eq!(edits[0]["args"]["add"][0]["steamid64"], s.sub_steam);
    assert_eq!(edits[0]["args"]["add"][0]["team"], "team1");

    // Connect details for the sub.
    let body: Value = app
        .get_with_token(&format!("/v1/matches/{}/server", s.match_id), &s.sub.token)
        .await
        .json();
    assert_eq!(body["data"]["is_participant"], true);
    assert_eq!(body["data"]["connect_password"], "pw98765432");

    // Lineup: listed on team A alongside the whole roster.
    let body: Value = app
        .get_with_token(
            &format!("/v1/matches/{}/substitutions/options", s.match_id),
            &s.fx.team_a.captain.token,
        )
        .await
        .json();
    let side_a = &body["data"][0];
    let active: Vec<&str> = side_a["active"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["display_name"].as_str().unwrap())
        .collect();
    assert!(active.contains(&"kongu_sub"), "{active:?}");
    assert_eq!(side_a["active"].as_array().unwrap().len(), 3);

    // A rebuilt config (Reload, re-queue) lists the sub; nobody was removed.
    let config = config_now(&state, &s, &reservation).await;
    let team1 = team_steams(&config, "team1");
    assert!(team1.contains(&s.sub_steam));
    assert!(team1.contains(&steam_for(1)) && team1.contains(&steam_for(2)));

    // Adding them again: already in the match.
    let (status, _) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": s.sub.player_id }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // A plain roster member cannot add anyone.
    let other = new_user(&app, "second_sub").await;
    link_steam(&app, other.player_id, &steam_for(77)).await;
    let (status, _) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": other.player_id }),
        &s.fx.team_a.member.token,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    agent.close().await;
}

/// Before the server exists, an add is applied at once and the first
/// config built at veto completion lists the sub.
#[tokio::test]
async fn test_pre_match_add_is_in_the_first_config() {
    let (app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(&app, &state, json!({})).await;

    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": s.sub.player_id }),
        &s.fx.team_b.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["status"], "applied");
    assert_eq!(body["data"]["registration_id"], s.fx.reg_b_id.to_string());

    // The first reservation's config (as request_assignment builds it).
    let pending = state
        .server_reservation_repo
        .create_pending(CreateServerReservation {
            id: ServerReservationId::new(),
            match_id: s.match_id.parse().unwrap(),
            kind: portal_core::types::ReservationKind::Match,
            connect_password: "pw".into(),
            gotv_password: None,
            config_token_hash: hash_token("c"),
            event_token_hash: hash_token(EVENT_TOKEN),
            config_token_expires_at: Utc::now(),
        })
        .await
        .unwrap();
    let config = config_now(&state, &s, &pending).await;
    assert!(team_steams(&config, "team2").contains(&s.sub_steam));
    assert!(!team_steams(&config, "team1").contains(&s.sub_steam));

    // The roster check labels them.
    let body: Value = app
        .get_auth(&format!("/v1/matches/{}/server/roster-check", s.match_id))
        .await
        .json();
    let team2 = body["data"]["teams"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["registration_id"] == s.fx.reg_b_id.to_string())
        .unwrap()
        .clone();
    let sub_row = team2["players"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["display_name"] == "kongu_sub")
        .unwrap()
        .clone();
    assert_eq!(sub_row["source"], "substitution");
}

/// The opposing side's players and roster are off limits; so is a player
/// over the elo cap, unless an admin overrides.
#[tokio::test]
async fn test_opposing_roster_and_elo_cap_block() {
    let (app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(
        &app,
        &state,
        json!({ "eligibility": { "max_rating_per_player": 1000 } }),
    )
    .await;

    // Listed for the other side: conflict.
    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": s.fx.team_b.member.player_id }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Taken off B's list but still on B's roster: blocked by the rule.
    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "kind": "remove", "player_out_id": s.fx.team_b.member.player_id }),
        &s.fx.team_b.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    // B member also has the default rating (1500 > 1000); check the roster
    // message is there.
    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": s.fx.team_b.member.player_id }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["detail"].as_str().unwrap().contains("roster"),
        "{body}"
    );

    // Elo cap: an unrated player counts as 1500, over the 1000 cap.
    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": s.sub.player_id }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // Captains are told the cap was broken, not the player's rating.
    let detail = body["detail"].as_str().unwrap();
    assert!(detail.contains("over the tournament rating cap"), "{body}");
    assert!(!detail.contains("1500"), "{body}");

    // A captain cannot override; an admin can, and the override is noted.
    let (status, _) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": s.sub.player_id, "override_rules": true }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({
            "player_in_id": s.sub.player_id,
            "registration_id": s.fx.reg_a_id,
            "override_rules": true,
            "reason": "both captains agreed"
        }),
        &s.fx.tokens.admin,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["source"], "admin");
    assert_eq!(body["data"]["reason"], "both captains agreed");
    // Every participant reads the warnings: the public wording, no rating.
    let warning = body["data"]["warnings"][0].as_str().unwrap();
    assert!(
        warning.starts_with("overridden by an organiser") && warning.contains("rating cap"),
        "{body}"
    );
    assert!(
        !body["data"]["warnings"].to_string().contains("1500"),
        "{body}"
    );

    // The candidate search says why a player is blocked.
    let body: Value = app
        .get_with_token(
            &format!(
                "/v1/matches/{}/substitutions/candidates?registration_id={}&q=kongu",
                s.match_id, s.fx.reg_a_id
            ),
            &s.fx.team_a.captain.token,
        )
        .await
        .json();
    let rows = body["data"].as_array().unwrap();
    assert!(!rows.is_empty(), "{body}");
    assert!(rows.iter().all(|r| r["blocked"].is_string()), "{body}");
    assert!(!body.to_string().contains("1500"), "{body}");
}

/// Under `admin_approval` a captain's add waits; approval applies it and a
/// rejection discards it.
#[tokio::test]
async fn test_admin_approval_mode() {
    let (app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(
        &app,
        &state,
        json!({ "game_server": { "substitution_policy": "admin_approval" } }),
    )
    .await;

    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": s.sub.player_id }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["status"], "awaiting_approval");
    let id = body["data"]["id"].as_str().unwrap().to_string();

    let probe = state
        .server_reservation_repo
        .create_pending(CreateServerReservation {
            id: ServerReservationId::new(),
            match_id: s.match_id.parse().unwrap(),
            kind: portal_core::types::ReservationKind::Match,
            connect_password: "pw".into(),
            gotv_password: None,
            config_token_hash: hash_token("c"),
            event_token_hash: hash_token(EVENT_TOKEN),
            config_token_expires_at: Utc::now(),
        })
        .await
        .unwrap();
    assert!(!team_steams(&config_now(&state, &s, &probe).await, "team1").contains(&s.sub_steam));
    state
        .server_reservation_repo
        .mark_failed(probe.id, "probe only")
        .await
        .unwrap();

    // Captains cannot approve.
    let response = app
        .post_with_token(
            &format!("/v1/matches/{}/substitutions/{id}/approve", s.match_id),
            &s.fx.team_a.captain.token,
        )
        .await;
    response.assert_status(StatusCode::FORBIDDEN);
    // A wrong match id in the path is refused.
    let response = app
        .post_with_token(
            &format!("/v1/matches/{}/substitutions/{id}/approve", Uuid::now_v7()),
            &s.fx.tokens.admin,
        )
        .await;
    response.assert_status(StatusCode::NOT_FOUND);

    let response = app
        .post_with_token(
            &format!("/v1/matches/{}/substitutions/{id}/approve", s.match_id),
            &s.fx.tokens.admin,
        )
        .await;
    response.assert_status(StatusCode::OK);
    let body: Value = response.json();
    assert_eq!(body["data"]["status"], "applied");
    assert!(body["data"]["approved_by"].is_string());
    assert!(team_steams(&config_now(&state, &s, &probe).await, "team1").contains(&s.sub_steam));

    // An admin's own add does not wait.
    let other = new_user(&app, "admin_added").await;
    link_steam(&app, other.player_id, &steam_for(55)).await;
    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": other.player_id, "registration_id": s.fx.reg_b_id }),
        &s.fx.tokens.admin,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["status"], "applied");

    // Reject.
    let third = new_user(&app, "rejected_sub").await;
    link_steam(&app, third.player_id, &steam_for(56)).await;
    let (_, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": third.player_id }),
        &s.fx.team_a.captain.token,
    )
    .await;
    let rid = body["data"]["id"].as_str().unwrap().to_string();
    let response = app
        .post_with_token(
            &format!("/v1/matches/{}/substitutions/{rid}/reject", s.match_id),
            &s.fx.tokens.admin,
        )
        .await;
    response.assert_status(StatusCode::NO_CONTENT);
    assert_eq!(
        substitution(&app, &s.match_id, &rid).await["status"],
        "rejected"
    );
}

/// A raw `matchzy_addplayer` through the console passthrough is recorded as
/// an admin substitution, and a Reload keeps the player.
#[tokio::test]
async fn test_raw_console_add_is_recorded_and_survives_reload() {
    let (mut app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(&app, &state, json!({})).await;
    let server_id = create_server(&app, "Console box").await;
    let agent = connect_agent(&mut app, &server_id, ok_script()).await;
    let _reservation = reserve(&state, &s, "Console box", ReservationStatus::Live).await;

    let command = format!("matchzy_addplayer {} team2 \"Kongu\"", s.sub_steam);
    let response = app
        .post_json(
            &format!("/v1/admin/game-servers/{server_id}/command"),
            &json!({ "command": command }),
        )
        .await;
    response.assert_status(StatusCode::OK);
    let body: Value = response.json();
    assert!(
        body["data"]["substitution_note"]
            .as_str()
            .unwrap()
            .starts_with("Recorded"),
        "{body}"
    );
    assert!(agent.lines().contains(&command));

    // An unknown Steam ID runs but is not recorded, and says so.
    let response = app
        .post_json(
            &format!("/v1/admin/game-servers/{server_id}/command"),
            &json!({ "command": format!("matchzy_addplayer {} team1 \"Ghost\"", steam_for(4242)) }),
        )
        .await;
    let body: Value = response.json();
    assert!(
        body["data"]["substitution_note"]
            .as_str()
            .unwrap()
            .contains("not recorded"),
        "{body}"
    );

    let body: Value = app
        .get_auth(&format!("/v1/matches/{}/substitutions", s.match_id))
        .await
        .json();
    let rows = body["data"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{body}");
    assert_eq!(rows[0]["source"], "console");
    assert_eq!(rows[0]["status"], "applied");

    // The roster check lists the raw commands for the Reload warning.
    let body: Value = app
        .get_auth(&format!("/v1/matches/{}/server/roster-check", s.match_id))
        .await
        .json();
    assert_eq!(
        body["data"]["console_roster_commands"]
            .as_array()
            .unwrap()
            .len(),
        2,
        "{body}"
    );

    // Reload: the new reservation's config still lists the sub on team2.
    let response = app
        .post_json(
            &format!("/v1/matches/{}/server/reload", s.match_id),
            &json!({ "reason": "test reload" }),
        )
        .await;
    response.assert_status(StatusCode::OK);
    let live = state
        .server_reservation_repo
        .find_live_by_match(s.match_id.parse().unwrap())
        .await
        .unwrap()
        .expect("a new reservation");
    let config = live.match_config.expect("config stored");
    assert!(
        team_steams(&config, "team2").contains(&s.sub_steam),
        "{config}"
    );

    // And a raw removal is recorded the same way.
    let response = app
        .post_json(
            &format!("/v1/admin/game-servers/{server_id}/command"),
            &json!({ "command": format!("matchzy_removeplayer {}", s.sub_steam) }),
        )
        .await;
    let body: Value = response.json();
    let note = body["data"]["substitution_note"]
        .as_str()
        .unwrap_or_default();
    // The reload may have moved the match to another server state; either
    // the removal was recorded or there was no loaded match to record it on.
    assert!(
        note.starts_with("Recorded") || note.contains("No portal match"),
        "{body}"
    );
    agent.close().await;
}

/// An agent that keeps refusing moves the substitution to `failed` after a
/// bounded number of attempts instead of retrying for ever.
#[tokio::test]
async fn test_stuck_applying_fails_after_bounded_attempts() {
    let (mut app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(&app, &state, json!({})).await;
    let server_id = create_server(&app, "Broken box").await;
    let script: Script = Arc::new(|line: &str| {
        if line == "roster_edit" {
            (false, "rcon: connection refused".to_string())
        } else {
            (true, String::new())
        }
    });
    let agent = connect_agent(&mut app, &server_id, script).await;
    let _reservation = reserve(&state, &s, "Broken box", ReservationStatus::Live).await;

    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": s.sub.player_id }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["status"], "applying");
    assert_eq!(body["data"]["attempts"], 1);
    let id = body["data"]["id"].as_str().unwrap().to_string();

    for _ in 1..substitution_flow::MAX_APPLY_ATTEMPTS {
        substitution_flow::sweep_applying(&state).await;
    }
    let row = substitution(&app, &s.match_id, &id).await;
    assert_eq!(row["status"], "failed", "{row}");
    assert_eq!(row["attempts"], substitution_flow::MAX_APPLY_ATTEMPTS);
    assert!(
        row["failure_reason"]
            .as_str()
            .unwrap()
            .contains("connection refused"),
        "{row}"
    );
    // Failed rows leave the effective lists.
    let reservation = state
        .server_reservation_repo
        .find_live_by_match(s.match_id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(
        !team_steams(&config_now(&state, &s, &reservation).await, "team1").contains(&s.sub_steam)
    );
    // Further sweeps send nothing more for it.
    let before = agent.commands("roster_edit").len();
    substitution_flow::sweep_applying(&state).await;
    assert_eq!(agent.commands("roster_edit").len(), before);
    agent.close().await;
}

/// Short-handed lowers the ready count to the team size minus one, not to
/// the roster size (a 5-man roster in a 3v3 used to send 4).
#[tokio::test]
async fn test_short_handed_ready_count_uses_team_size() {
    let (mut app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(
        &app,
        &state,
        json!({ "game_server": { "players_per_team": 3 } }),
    )
    .await;
    // Grow team A's roster to five.
    for i in 0..3 {
        let extra = new_user(&app, &format!("a_extra_{i}")).await;
        link_steam(&app, extra.player_id, &steam_for(10 + i)).await;
        LeagueTeamMemberBuilder::new()
            .team_season_id(s.fx.team_a.team_season_id)
            .player_id(extra.player_id)
            .player()
            .build_persisted(app.pool())
            .await;
    }
    let server_id = create_server(&app, "Short box").await;
    let agent = connect_agent(&mut app, &server_id, ok_script()).await;
    let _reservation = reserve(&state, &s, "Short box", ReservationStatus::Ready).await;

    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "kind": "short", "player_out_id": s.fx.team_a.member.player_id }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["status"], "applied");
    let edits = agent.wait_for_commands("roster_edit", 1).await;
    assert_eq!(edits[0]["args"]["remove"], json!([steam_for(2)]));
    wait_for(10, || async {
        agent
            .lines()
            .contains(&"css_readyrequired 2".to_string())
            .then_some(())
    })
    .await;
    agent.close().await;
}

/// While a map is live a swap adds the incoming player at once but only
/// removes the outgoing one at the next round end.
#[tokio::test]
async fn test_live_swap_removes_at_round_end() {
    let (mut app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(&app, &state, json!({})).await;
    let server_id = create_server(&app, "Swap box").await;
    let agent = connect_agent(&mut app, &server_id, ok_script()).await;
    let reservation = reserve(&state, &s, "Swap box", ReservationStatus::Live).await;

    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({
            "kind": "swap",
            "player_out_id": s.fx.team_a.member.player_id,
            "player_in_id": s.sub.player_id
        }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["status"], "applying");
    assert_eq!(body["data"]["player_in_on_server"], true);
    let id = body["data"]["id"].as_str().unwrap().to_string();
    let edits = agent.wait_for_commands("roster_edit", 1).await;
    assert_eq!(edits[0]["args"]["remove"], json!([]));

    // The sweep does not kick mid-round either.
    substitution_flow::sweep_applying(&state).await;
    assert_eq!(agent.commands("roster_edit").len(), 1);

    substitution_flow::retry_applying_substitutions(&state, &reservation, ApplyTrigger::RoundEnd)
        .await;
    let edits = agent.wait_for_commands("roster_edit", 2).await;
    assert_eq!(edits[1]["args"]["remove"], json!([steam_for(2)]));
    assert_eq!(edits[1]["args"]["add"], json!([]));
    assert_eq!(
        substitution(&app, &s.match_id, &id).await["status"],
        "applied"
    );
    agent.close().await;
}

async fn sql(app: &TestApp, query: &str, id: Uuid) {
    sqlx::query(query)
        .bind(id)
        .execute(app.pool())
        .await
        .unwrap();
}

/// A team-2 add while live goes to `team2` on the server.
#[tokio::test]
async fn test_team2_side_add_mid_match() {
    let (mut app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(&app, &state, json!({})).await;
    let server_id = create_server(&app, "Team2 box").await;
    let agent = connect_agent(&mut app, &server_id, ok_script()).await;
    let reservation = reserve(&state, &s, "Team2 box", ReservationStatus::Live).await;

    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": s.sub.player_id }),
        &s.fx.team_b.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["registration_id"], s.fx.reg_b_id.to_string());
    let edits = agent.wait_for_commands("roster_edit", 1).await;
    assert_eq!(edits[0]["args"]["add"][0]["team"], "team2");
    let config = config_now(&state, &s, &reservation).await;
    assert!(team_steams(&config, "team2").contains(&s.sub_steam));
    assert!(!team_steams(&config, "team1").contains(&s.sub_steam));
    agent.close().await;
}

/// On a PUG side every member gets `Player` from the veto check; only the
/// captain may add substitutes or search for them.
#[tokio::test]
async fn test_pug_member_cannot_add_substitutes() {
    let (app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(&app, &state, json!({})).await;
    let adhoc: Uuid = sqlx::query_scalar(
        "INSERT INTO tournament_adhoc_teams (tournament_id, name) VALUES ($1, 'Pug A') RETURNING id",
    )
    .bind(s.fx.tournament_id)
    .fetch_one(app.pool())
    .await
    .unwrap();
    for (player, captain) in [
        (s.fx.team_a.captain.player_id, true),
        (s.fx.team_a.member.player_id, false),
    ] {
        sqlx::query(
            "INSERT INTO tournament_adhoc_team_members (adhoc_team_id, player_id, is_captain) \
             VALUES ($1, $2, $3)",
        )
        .bind(adhoc)
        .bind(player)
        .bind(captain)
        .execute(app.pool())
        .await
        .unwrap();
    }
    sqlx::query(
        "UPDATE tournament_registrations SET team_season_id = NULL, adhoc_team_id = $2 \
         WHERE id = $1",
    )
    .bind(s.fx.reg_a_id)
    .bind(adhoc)
    .execute(app.pool())
    .await
    .unwrap();

    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": s.sub.player_id, "registration_id": s.fx.reg_a_id }),
        &s.fx.team_a.member.token,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let response = app
        .get_with_token(
            &format!(
                "/v1/matches/{}/substitutions/candidates?registration_id={}&q=kongu",
                s.match_id, s.fx.reg_a_id
            ),
            &s.fx.team_a.member.token,
        )
        .await;
    response.assert_status(StatusCode::FORBIDDEN);

    // The PUG captain can.
    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": s.sub.player_id }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// A swap whose removal keeps failing leaves the substitute playing: the
/// row stays `applying` with a note, the sub stays in every config, the
/// side is told once, the sweep stops retrying and round ends keep trying.
#[tokio::test]
async fn test_swap_removal_failure_keeps_the_add() {
    let (mut app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(&app, &state, json!({})).await;
    let server_id = create_server(&app, "Stuck swap box").await;
    let script: crate::common::agent::FrameScript = Arc::new(|frame: &Value| {
        let removes = frame["args"]["remove"]
            .as_array()
            .is_some_and(|r| !r.is_empty());
        if frame["cmd"] == "roster_edit" && removes {
            (false, "rcon: connection refused".to_string())
        } else if frame["cmd"] == "roster_edit" {
            (true, matchzy_roster_reply(frame))
        } else {
            (true, String::new())
        }
    });
    let addr = app.start_server().await;
    let agent = FakeAgent::connect_with(addr, &server_id, script).await;
    agent.heartbeat("none", None).await;
    wait_until_allocatable(&app, &server_id).await;
    let reservation = reserve(&state, &s, "Stuck swap box", ReservationStatus::Live).await;

    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({
            "kind": "swap",
            "player_out_id": s.fx.team_a.member.player_id,
            "player_in_id": s.sub.player_id
        }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["player_in_on_server"], true);
    let id = body["data"]["id"].as_str().unwrap().to_string();

    for _ in 0..substitution_flow::MAX_APPLY_ATTEMPTS {
        substitution_flow::retry_applying_substitutions(
            &state,
            &reservation,
            ApplyTrigger::RoundEnd,
        )
        .await;
    }
    let row = substitution(&app, &s.match_id, &id).await;
    assert_eq!(row["status"], "applying", "{row}");
    assert_eq!(row["attempts"], substitution_flow::MAX_APPLY_ATTEMPTS);
    assert_eq!(row["player_in_on_server"], true);
    assert!(
        row["failure_reason"]
            .as_str()
            .unwrap()
            .contains("the substitute is playing"),
        "{row}"
    );
    // The sub is still in every config; the outgoing player is not.
    let config = config_now(&state, &s, &reservation).await;
    let team1 = team_steams(&config, "team1");
    assert!(team1.contains(&s.sub_steam), "{config}");
    assert!(!team1.contains(&steam_for(2)), "{config}");
    // The sub keeps the connect details.
    let body: Value = app
        .get_with_token(&format!("/v1/matches/{}/server", s.match_id), &s.sub.token)
        .await
        .json();
    assert_eq!(body["data"]["is_participant"], true);
    // The side was told once.
    let told: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT dedupe_key) FROM notifications WHERE kind = 'substitution_failed'",
    )
    .fetch_one(app.pool())
    .await
    .unwrap();
    assert_eq!(told, 1);

    // The sweep leaves it alone; a round end tries again.
    let before = agent.commands("roster_edit").len();
    substitution_flow::sweep_applying(&state).await;
    assert_eq!(agent.commands("roster_edit").len(), before);
    substitution_flow::retry_applying_substitutions(&state, &reservation, ApplyTrigger::RoundEnd)
        .await;
    agent.wait_for_commands("roster_edit", before + 1).await;
    agent.close().await;
}

/// A backup restore brings back the roster MatchZy saved; the portal puts
/// the substitutions back on top with one roster edit.
#[tokio::test]
async fn test_backup_restore_reapplies_substitutions() {
    let (mut app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(&app, &state, json!({})).await;
    let server_id = create_server(&app, "Restore box").await;
    // While `silent`, roster edits run but RCON brings no reply back.
    let silent = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let quiet = Arc::clone(&silent);
    let script: Script = Arc::new(move |line: &str| {
        if line == "roster_edit" {
            if quiet.load(std::sync::atomic::Ordering::SeqCst) {
                (true, String::new())
            } else {
                (true, MATCHZY_OK.to_string())
            }
        } else {
            (true, format!("ran: {line}"))
        }
    });
    let agent = connect_agent(&mut app, &server_id, script).await;
    let reservation = reserve(&state, &s, "Restore box", ReservationStatus::Live).await;

    // An add on team 1 and a short on team 2.
    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": s.sub.player_id }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "kind": "remove", "player_out_id": s.fx.team_b.member.player_id }),
        &s.fx.team_b.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    substitution_flow::retry_applying_substitutions(&state, &reservation, ApplyTrigger::RoundEnd)
        .await;

    let mid = reservation.matchzy_id;
    // The backup predates both: MatchZy's rosters as first loaded.
    upload_backup(
        &app,
        mid,
        3,
        &[&steam_for(1), &steam_for(2)],
        &[&steam_for(3), &steam_for(4)],
    )
    .await;
    agent.clear();

    let response = app
        .post_json(
            &format!("/v1/matches/{}/server/restore", s.match_id),
            &json!({}),
        )
        .await;
    response.assert_status(StatusCode::OK);
    let body: Value = response.json();
    let note = body["data"]["substitutes_note"].as_str().unwrap();
    assert!(
        note.contains("once MatchZy reports the restore loaded"),
        "{body}"
    );
    assert!(
        reapply_status(&app, &s).await["pending_since"].is_string(),
        "the roster check shows the outstanding re-apply"
    );

    // A round end before MatchZy reports the restore loaded (the round
    // being replaced) sends nothing: the backup's rosters are not in yet.
    let event = |e: &str, round: i64| {
        json!({"event": e, "matchid": mid, "map_number": 0, "round_number": round,
               "filename": "a.json"})
    };
    assert_eq!(
        post_event(&app, EVENT_TOKEN, &event("round_end", 3)).await,
        StatusCode::OK
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(agent.commands("roster_edit").is_empty());

    // backup_loaded: the re-apply runs, but MatchZy's reply does not come
    // back, so it stays outstanding.
    silent.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        post_event(&app, EVENT_TOKEN, &event("backup_loaded", 3)).await,
        StatusCode::OK
    );
    let edits = agent.wait_for_commands("roster_edit", 1).await;
    // Exactly the difference from the backup: the sub back on team 1, the
    // taken-out player off again.
    assert_eq!(edits[0]["args"]["add"][0]["steamid64"], s.sub_steam);
    assert_eq!(edits[0]["args"]["add"][0]["team"], "team1");
    assert_eq!(edits[0]["args"]["add"].as_array().unwrap().len(), 1);
    assert_eq!(edits[0]["args"]["remove"], json!([steam_for(4)]));
    let status = reapply_status(&app, &s).await;
    assert!(status["pending_since"].is_string(), "{status}");
    assert!(
        status["note"]
            .as_str()
            .unwrap()
            .contains("Not put back yet"),
        "{status}"
    );

    // The next round end retries it, and MatchZy confirms.
    silent.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        post_event(&app, EVENT_TOKEN, &event("round_end", 4)).await,
        StatusCode::OK
    );
    let edits = agent.wait_for_commands("roster_edit", 2).await;
    assert_eq!(edits[1]["args"], edits[0]["args"]);
    let status = reapply_status(&app, &s).await;
    assert!(status["pending_since"].is_null(), "{status}");
    assert!(
        status["note"]
            .as_str()
            .unwrap()
            .starts_with("Put the substitutions back"),
        "{status}"
    );

    // Done means done: a later round end sends nothing more.
    assert_eq!(
        post_event(&app, EVENT_TOKEN, &event("round_end", 5)).await,
        StatusCode::OK
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(agent.commands("roster_edit").len(), 2);
    agent.close().await;
}

/// A backup that lists a substitute for the other side (taken before an
/// admin moved them): the re-apply removes and re-adds them on their side.
/// One that already lists everyone as they are sends nothing.
#[tokio::test]
async fn test_backup_restore_moves_players_listed_for_the_wrong_side() {
    let (mut app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(&app, &state, json!({})).await;
    let server_id = create_server(&app, "Moved box").await;
    let agent = connect_agent(&mut app, &server_id, ok_script()).await;
    let reservation = reserve(&state, &s, "Moved box", ReservationStatus::Live).await;
    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": s.sub.player_id }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let mid = reservation.matchzy_id;
    let restore = async || {
        let response = app
            .post_json(
                &format!("/v1/matches/{}/server/restore", s.match_id),
                &json!({}),
            )
            .await;
        response.assert_status(StatusCode::OK);
    };

    // The backup has the sub on team 2.
    upload_backup(
        &app,
        mid,
        3,
        &[&steam_for(1), &steam_for(2)],
        &[&steam_for(3), &steam_for(4), &s.sub_steam],
    )
    .await;
    agent.clear();
    restore().await;
    let loaded = json!({"event": "backup_loaded", "matchid": mid, "map_number": 0,
                        "round_number": 3, "filename": "b.json"});
    assert_eq!(post_event(&app, EVENT_TOKEN, &loaded).await, StatusCode::OK);
    let edits = agent.wait_for_commands("roster_edit", 1).await;
    assert_eq!(edits[0]["args"]["remove"], json!([s.sub_steam]));
    assert_eq!(edits[0]["args"]["add"][0]["steamid64"], s.sub_steam);
    assert_eq!(edits[0]["args"]["add"][0]["team"], "team1");
    let status = reapply_status(&app, &s).await;
    assert!(
        status["note"].as_str().unwrap().contains("1 moved"),
        "{status}"
    );

    // A later backup already has everyone where they are: nothing to send.
    upload_backup(
        &app,
        mid,
        5,
        &[&steam_for(1), &steam_for(2), &s.sub_steam],
        &[&steam_for(3), &steam_for(4)],
    )
    .await;
    restore().await;
    let loaded = json!({"event": "backup_loaded", "matchid": mid, "map_number": 0,
                        "round_number": 5, "filename": "c.json"});
    assert_eq!(post_event(&app, EVENT_TOKEN, &loaded).await, StatusCode::OK);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(agent.commands("roster_edit").len(), 1);
    let status = reapply_status(&app, &s).await;
    assert!(status["pending_since"].is_null(), "{status}");
    assert!(
        status["note"]
            .as_str()
            .unwrap()
            .contains("nothing to put back"),
        "{status}"
    );
    agent.close().await;
}

/// Upload a round backup in MatchZy's format (`BackupManagement.cs`): an
/// object of strings, each team serialized by Newtonsoft.
async fn upload_backup(app: &TestApp, mid: i64, round: u32, team1: &[&str], team2: &[&str]) {
    let team = |players: &[&str]| {
        let players: serde_json::Map<String, Value> = players
            .iter()
            .map(|p| ((*p).to_string(), json!("player")))
            .collect();
        json!({"id": "", "teamName": "T", "teamFlag": "", "teamTag": "",
               "teamPlayers": players, "seriesScore": 0})
        .to_string()
    };
    let body = json!({
        "matchid": mid.to_string(), "round": format!("{round:02}"),
        "team1": team(team1), "team2": team(team2),
    });
    let status = app
        .post_bytes_with_headers(
            "/v1/gameserver/backups",
            body.to_string().into_bytes(),
            &[
                ("authorization", &format!("Bearer {EVENT_TOKEN}")),
                (
                    "matchzy-filename",
                    &format!("matchzy_{mid}_0_round{round:02}.json"),
                ),
                ("matchzy-matchid", &mid.to_string()),
                ("matchzy-mapnumber", "0"),
                ("matchzy-roundnumber", &round.to_string()),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK);
}

/// The roster check's view of the re-apply after a restore.
async fn reapply_status(app: &TestApp, s: &Setup) -> Value {
    let body: Value = app
        .get_auth(&format!("/v1/matches/{}/server/roster-check", s.match_id))
        .await
        .json();
    body["data"]["substitutions_reapply"].clone()
}

/// Two captains adding the same player at the same moment: one wins, the
/// other is told the player is on the other side.
#[tokio::test]
async fn test_concurrent_adds_cannot_list_a_player_on_both_sides() {
    let (app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(&app, &state, json!({})).await;
    for i in 0..3_u64 {
        let player = new_user(&app, &format!("racer_{i}")).await;
        link_steam(&app, player.player_id, &steam_for(1000 + i)).await;
        let body = json!({ "player_in_id": player.player_id });
        let (a, b) = tokio::join!(
            add_sub(&app, &s.match_id, body.clone(), &s.fx.team_a.captain.token),
            add_sub(&app, &s.match_id, body.clone(), &s.fx.team_b.captain.token),
        );
        let created = [a.0, b.0]
            .iter()
            .filter(|st| **st == StatusCode::CREATED)
            .count();
        assert_eq!(created, 1, "{a:?} {b:?}");
        assert!([a.0, b.0].contains(&StatusCode::CONFLICT), "{a:?} {b:?}");
    }
}

/// Under `admin_approval` the checks run again on approval: a player who
/// joined the other side's roster (or was banned) since the request is
/// refused.
#[tokio::test]
async fn test_approval_rechecks_the_incoming_player() {
    let (app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(
        &app,
        &state,
        json!({ "game_server": { "substitution_policy": "admin_approval" } }),
    )
    .await;
    let mut ids = Vec::new();
    for (name, steam) in [("joins_b", 71), ("gets_banned", 72)] {
        let player = new_user(&app, name).await;
        link_steam(&app, player.player_id, &steam_for(steam)).await;
        let (status, body) = add_sub(
            &app,
            &s.match_id,
            json!({ "player_in_id": player.player_id }),
            &s.fx.team_a.captain.token,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["data"]["status"], "awaiting_approval");
        ids.push((player, body["data"]["id"].as_str().unwrap().to_string()));
    }
    // One joins team B's roster, the other is suspended.
    LeagueTeamMemberBuilder::new()
        .team_season_id(s.fx.team_b.team_season_id)
        .player_id(ids[0].0.player_id)
        .player()
        .build_persisted(app.pool())
        .await;
    sql(
        &app,
        "UPDATE users SET status = 'suspended' WHERE id = $1",
        ids[1].0.user_id,
    )
    .await;

    let approve = |id: &str| format!("/v1/matches/{}/substitutions/{id}/approve", s.match_id);
    let response = app
        .post_with_token(&approve(&ids[0].1), &s.fx.tokens.admin)
        .await;
    response.assert_status(StatusCode::CONFLICT);
    let response = app
        .post_with_token(&approve(&ids[1].1), &s.fx.tokens.admin)
        .await;
    response.assert_status(StatusCode::BAD_REQUEST);
    for (_, id) in &ids {
        assert_eq!(
            substitution(&app, &s.match_id, id).await["status"],
            "awaiting_approval"
        );
    }
}

/// Once the result is in, captains cannot change the lineup; an admin can
/// with a reason. Banned or suspended players cannot be added at all.
#[tokio::test]
async fn test_closed_match_states_and_barred_players() {
    let (app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(&app, &state, json!({})).await;

    // Suspended account.
    sql(
        &app,
        "UPDATE users SET status = 'suspended' WHERE id = $1",
        s.sub.user_id,
    )
    .await;
    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": s.sub.player_id }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("banned or suspended"),
        "{body}"
    );
    sql(
        &app,
        "UPDATE users SET status = 'active' WHERE id = $1",
        s.sub.user_id,
    )
    .await;

    // A tournament ban, even for an admin with an override.
    sqlx::query(
        "INSERT INTO bans (user_id, ban_type, reason, scope_type, scope_id) \
         VALUES ($1, 'tournament', 'smurfing', 'tournament', $2)",
    )
    .bind(s.sub.user_id)
    .bind(s.fx.tournament_id)
    .execute(app.pool())
    .await
    .unwrap();
    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({
            "player_in_id": s.sub.player_id,
            "registration_id": s.fx.reg_a_id,
            "override_rules": true,
            "reason": "try anyway"
        }),
        &s.fx.tokens.admin,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    sql(
        &app,
        "UPDATE bans SET lifted_at = NOW() WHERE user_id = $1",
        s.sub.user_id,
    )
    .await;

    for match_status in ["awaiting_result", "disputed"] {
        sqlx::query("UPDATE tournament_matches SET status = $2 WHERE id = $1")
            .bind(s.fx.match_id)
            .bind(match_status)
            .execute(app.pool())
            .await
            .unwrap();
        let (status, body) = add_sub(
            &app,
            &s.match_id,
            json!({ "player_in_id": s.sub.player_id }),
            &s.fx.team_a.captain.token,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{match_status}: {body}");
        let (status, body) = add_sub(
            &app,
            &s.match_id,
            json!({ "player_in_id": s.sub.player_id, "registration_id": s.fx.reg_a_id }),
            &s.fx.tokens.admin,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{match_status}: {body}");
        assert!(
            body["detail"].as_str().unwrap().contains("reason"),
            "{body}"
        );
    }
    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({
            "player_in_id": s.sub.player_id,
            "registration_id": s.fx.reg_a_id,
            "reason": "played map 2 for them; correcting the record"
        }),
        &s.fx.tokens.admin,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// Status changes only happen from the states that lead there: a cancel
/// after the row was applied (or an apply after a cancel) is a no-op.
#[tokio::test]
async fn test_status_changes_are_guarded() {
    use portal_core::types::SubstitutionStatus;
    use portal_domain::repositories::MatchSubstitutionRepository as _;
    let (app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(&app, &state, json!({})).await;
    let (_, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": s.sub.player_id }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(body["data"]["status"], "applied");
    let id = body["data"]["id"].as_str().unwrap().parse().unwrap();
    let repo = &state.match_substitution_repo;
    assert!(
        !repo
            .set_status(id, SubstitutionStatus::Cancelled, None, None)
            .await
            .unwrap()
    );
    assert!(
        !repo
            .set_status(id, SubstitutionStatus::Failed, None, None)
            .await
            .unwrap()
    );
    assert_eq!(
        substitution(&app, &s.match_id, &id.to_string()).await["status"],
        "applied"
    );

    // Cancelled first: a late apply does nothing.
    let other = new_user(&app, "late_apply").await;
    link_steam(&app, other.player_id, &steam_for(61)).await;
    sqlx::query("UPDATE tournaments SET settings = jsonb_set(settings, '{game_server,substitution_policy}', '\"admin_approval\"') WHERE id = $1")
        .bind(s.fx.tournament_id)
        .execute(app.pool())
        .await
        .unwrap();
    let (_, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": other.player_id }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(body["data"]["status"], "awaiting_approval", "{body}");
    let rid: portal_core::ids::MatchSubstitutionId =
        body["data"]["id"].as_str().unwrap().parse().unwrap();
    assert!(
        repo.set_status(rid, SubstitutionStatus::Cancelled, None, None)
            .await
            .unwrap()
    );
    assert!(!repo.mark_applied(rid, Utc::now()).await.unwrap());
    assert!(
        !repo
            .set_status(rid, SubstitutionStatus::Pending, None, None)
            .await
            .unwrap()
    );
    assert_eq!(
        substitution(&app, &s.match_id, &rid.to_string()).await["status"],
        "cancelled"
    );
}

/// MatchZy's error replies are not recorded; a move between sides is only
/// recorded when MatchZy confirms it.
#[tokio::test]
async fn test_console_records_only_what_matchzy_applied() {
    let (mut app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(&app, &state, json!({})).await;
    let server_id = create_server(&app, "Picky box").await;
    let sub_steam = s.sub_steam.clone();
    let member_steam = steam_for(2);
    let script: Script = Arc::new(move |line: &str| {
        if line.contains(&sub_steam) {
            (true, "No match is setup!".to_string())
        } else if line.starts_with("matchzy_addplayer") && line.contains(&member_steam) {
            if line.contains("team2") && line.contains("Confirm") {
                (
                    true,
                    "Player Confirm added to team2 successfully!".to_string(),
                )
            } else {
                (true, String::new())
            }
        } else if line == "roster_edit" {
            (true, MATCHZY_OK.to_string())
        } else {
            (true, format!("ran: {line}"))
        }
    });
    let agent = connect_agent(&mut app, &server_id, script).await;
    let _reservation = reserve(&state, &s, "Picky box", ReservationStatus::Live).await;
    let run = |command: String| {
        let app = &app;
        let server_id = server_id.clone();
        async move {
            let response = app
                .post_json(
                    &format!("/v1/admin/game-servers/{server_id}/command"),
                    &json!({ "command": command }),
                )
                .await;
            response.assert_status(StatusCode::OK);
            let body: Value = response.json();
            body["data"]["substitution_note"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        }
    };

    let note = run(format!("matchzy_addplayer {} team1 \"Kongu\"", s.sub_steam)).await;
    assert!(
        note.contains("did not apply") && note.contains("No match"),
        "{note}"
    );

    // Team A's member moved to team 2 without a confirmation: not recorded.
    let note = run(format!(
        "matchzy_addplayer {} team2 \"Quiet\"",
        steam_for(2)
    ))
    .await;
    assert!(note.contains("did not confirm"), "{note}");
    let rows: Value = app
        .get_auth(&format!("/v1/matches/{}/substitutions", s.match_id))
        .await
        .json();
    assert_eq!(rows["data"].as_array().unwrap().len(), 0, "{rows}");

    // Confirmed: recorded as a removal from A and an add to B.
    let note = run(format!(
        "matchzy_addplayer {} team2 \"Confirm\"",
        steam_for(2)
    ))
    .await;
    assert!(note.starts_with("Recorded"), "{note}");
    let rows: Value = app
        .get_auth(&format!("/v1/matches/{}/substitutions", s.match_id))
        .await
        .json();
    let kinds: Vec<&str> = rows["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["remove", "add"], "{rows}");
    agent.close().await;
}

/// A roster edit MatchZy does not confirm (no reply, or "Failed to add" for
/// a player not listed for the side) is a failed attempt, not a success.
/// An admin then adding the player by hand in the console completes the
/// waiting request instead of tripping over it.
#[tokio::test]
async fn test_unconfirmed_add_retries_and_console_completes_it() {
    let (mut app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(&app, &state, json!({})).await;
    let server_id = create_server(&app, "Mute box").await;
    let sub_steam = s.sub_steam.clone();
    let script: Script = Arc::new(move |line: &str| {
        if line == "roster_edit" {
            (true, String::new())
        } else if line.starts_with("matchzy_addplayer") && line.contains(&sub_steam) {
            (
                true,
                "Player Kongu added to team1 successfully!".to_string(),
            )
        } else {
            (true, format!("ran: {line}"))
        }
    });
    let agent = connect_agent(&mut app, &server_id, script).await;
    let reservation = reserve(&state, &s, "Mute box", ReservationStatus::Live).await;

    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": s.sub.player_id }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["data"]["id"].as_str().unwrap().to_string();
    agent.wait_for_commands("roster_edit", 1).await;
    let row = substitution(&app, &s.match_id, &id).await;
    assert_eq!(row["status"], "applying", "{row}");
    assert!(
        row["failure_reason"]
            .as_str()
            .unwrap()
            .contains("did not confirm"),
        "{row}"
    );

    let response = app
        .post_json(
            &format!("/v1/admin/game-servers/{server_id}/command"),
            &json!({ "command": format!("matchzy_addplayer {} team1 \"Kongu\"", s.sub_steam) }),
        )
        .await;
    response.assert_status(StatusCode::OK);
    let body: Value = response.json();
    let note = body["data"]["substitution_note"].as_str().unwrap();
    assert!(note.starts_with("Matched the waiting request"), "{note}");

    let rows: Value = app
        .get_auth(&format!("/v1/matches/{}/substitutions", s.match_id))
        .await
        .json();
    let rows = rows["data"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "no duplicate row: {rows:?}");
    assert_eq!(rows[0]["status"], "applied");
    let config = config_now(&state, &s, &reservation).await;
    assert!(team_steams(&config, "team1").contains(&s.sub_steam));
    agent.close().await;
}

/// A console removal of a player whose short-handed request is waiting for
/// approval completes that request (approved by the admin), so a later
/// approval cannot apply it again and lower the ready count twice.
#[tokio::test]
async fn test_console_remove_completes_an_awaiting_short() {
    let (mut app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(
        &app,
        &state,
        json!({ "game_server": { "substitution_policy": "admin_approval" } }),
    )
    .await;
    let server_id = create_server(&app, "Approve box").await;
    let member_steam = steam_for(2);
    let script: Script = Arc::new(move |line: &str| {
        if line == "roster_edit" {
            (true, MATCHZY_OK.to_string())
        } else if line == format!("matchzy_removeplayer {member_steam}") {
            (true, format!("Successfully removed player {member_steam}"))
        } else {
            (true, format!("ran: {line}"))
        }
    });
    let agent = connect_agent(&mut app, &server_id, script).await;
    let _reservation = reserve(&state, &s, "Approve box", ReservationStatus::Ready).await;

    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "kind": "short", "player_out_id": s.fx.team_a.member.player_id }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["status"], "awaiting_approval");
    let id = body["data"]["id"].as_str().unwrap().to_string();

    let response = app
        .post_json(
            &format!("/v1/admin/game-servers/{server_id}/command"),
            &json!({ "command": format!("matchzy_removeplayer {}", steam_for(2)) }),
        )
        .await;
    response.assert_status(StatusCode::OK);
    let body: Value = response.json();
    let note = body["data"]["substitution_note"].as_str().unwrap();
    assert!(note.starts_with("Matched the waiting request"), "{note}");
    let row = substitution(&app, &s.match_id, &id).await;
    assert_eq!(row["status"], "applied", "{row}");
    assert!(row["approved_by"].is_string(), "{row}");
    wait_for(10, || async {
        agent
            .lines()
            .iter()
            .any(|l| l.starts_with("css_readyrequired"))
            .then_some(())
    })
    .await;

    // Approving it now is refused, and the ready count is not lowered again.
    let response = app
        .post_with_token(
            &format!("/v1/matches/{}/substitutions/{id}/approve", s.match_id),
            &s.fx.tokens.admin,
        )
        .await;
    assert!(response.status.is_client_error(), "{}", response.status);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let ready: Vec<String> = agent
        .lines()
        .into_iter()
        .filter(|l| l.starts_with("css_readyrequired"))
        .collect();
    assert_eq!(ready.len(), 1, "{ready:?}");
    agent.close().await;
}

/// A second restore supersedes the first: the first's late `backup_loaded`
/// (another round) is ignored, and only the second's runs the re-apply,
/// against the second backup's rosters. A player rostered after the config
/// was built is not added by it.
#[tokio::test]
async fn test_second_restore_supersedes_the_first() {
    let (mut app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(&app, &state, json!({})).await;
    let server_id = create_server(&app, "Twice box").await;
    let agent = connect_agent(&mut app, &server_id, ok_script()).await;
    let reservation = reserve(&state, &s, "Twice box", ReservationStatus::Live).await;
    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": s.sub.player_id }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    // Rostered after the config was built: never on the server.
    let late = new_user(&app, "late_joiner").await;
    link_steam(&app, late.player_id, &steam_for(77)).await;
    LeagueTeamMemberBuilder::new()
        .team_season_id(s.fx.team_a.team_season_id)
        .player_id(late.player_id)
        .player()
        .build_persisted(app.pool())
        .await;

    let mid = reservation.matchzy_id;
    let restore = async |before_round: i64| {
        let response = app
            .post_json(
                &format!("/v1/matches/{}/server/restore", s.match_id),
                &json!({ "before_round": before_round }),
            )
            .await;
        response.assert_status(StatusCode::OK);
    };
    let loaded = |round: i64| {
        json!({"event": "backup_loaded", "matchid": mid, "map_number": 0,
               "round_number": round, "filename": "0b9e.json"})
    };
    // Round 3's backup predates the sub; round 5's already has them.
    upload_backup(
        &app,
        mid,
        3,
        &[&steam_for(1), &steam_for(2)],
        &[&steam_for(3), &steam_for(4)],
    )
    .await;
    upload_backup(
        &app,
        mid,
        5,
        &[&steam_for(1), &steam_for(2), &s.sub_steam],
        &[&steam_for(3), &steam_for(4)],
    )
    .await;
    agent.clear();
    restore(5).await;
    restore(3).await;

    // Round 5's late backup_loaded belongs to the superseded restore.
    assert_eq!(
        post_event(&app, EVENT_TOKEN, &loaded(5)).await,
        StatusCode::OK
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(agent.commands("roster_edit").is_empty());
    let status = reapply_status(&app, &s).await;
    assert!(status["loaded_at"].is_null(), "{status}");

    // Round 3's: the re-apply runs against round 3's rosters, and the late
    // roster addition stays off the server.
    assert_eq!(
        post_event(&app, EVENT_TOKEN, &loaded(3)).await,
        StatusCode::OK
    );
    let edits = agent.wait_for_commands("roster_edit", 1).await;
    let adds = edits[0]["args"]["add"].as_array().unwrap();
    assert_eq!(adds.len(), 1, "{edits:?}");
    assert_eq!(adds[0]["steamid64"], s.sub_steam);
    assert!(reapply_status(&app, &s).await["pending_since"].is_null());
    agent.close().await;
}

/// An attempt for a superseded restore cannot settle (or clear) the newer
/// restore's re-apply.
#[tokio::test]
async fn test_superseded_attempt_cannot_settle_the_newer_restore() {
    use portal_domain::repositories::ScheduleSubstitutionReapply;
    let (app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(&app, &state, json!({})).await;
    let _ = &app;
    let match_id: TournamentMatchId = s.match_id.parse().unwrap();
    let reservation = state
        .server_reservation_repo
        .create_pending(CreateServerReservation {
            id: ServerReservationId::new(),
            match_id,
            kind: portal_core::types::ReservationKind::Match,
            connect_password: "pw".into(),
            gotv_password: None,
            config_token_hash: hash_token("c"),
            event_token_hash: hash_token("e"),
            config_token_expires_at: Utc::now(),
        })
        .await
        .unwrap();
    let repo = &state.server_reservation_repo;
    let schedule = |generation, round| ScheduleSubstitutionReapply {
        generation,
        backup_key: None,
        map_number: Some(0),
        round_number: Some(round),
        note: "waiting",
    };
    let first = Uuid::now_v7();
    repo.schedule_substitutions_reapply(reservation.id, schedule(first, 3))
        .await
        .unwrap();
    assert_eq!(
        repo.mark_substitutions_reapply_loaded(reservation.id, Some(0), Some(3))
            .await
            .unwrap(),
        Some(first)
    );
    let claimed = repo
        .claim_substitutions_reapply(reservation.id)
        .await
        .unwrap()
        .expect("claimed");
    assert_eq!(claimed.generation, Some(first));

    // A second restore while the first attempt is in flight.
    let second = Uuid::now_v7();
    repo.schedule_substitutions_reapply(reservation.id, schedule(second, 5))
        .await
        .unwrap();
    assert!(
        !repo
            .settle_substitutions_reapply(reservation.id, first, "done", true, false)
            .await
            .unwrap()
    );
    let state_now = repo
        .substitutions_reapply(reservation.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state_now.generation, Some(second));
    assert!(state_now.since.is_some() && state_now.loaded_at.is_none());
    // The first's backup_loaded does not match; the second's does.
    assert_eq!(
        repo.mark_substitutions_reapply_loaded(reservation.id, Some(0), Some(3))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        repo.mark_substitutions_reapply_loaded(reservation.id, Some(0), Some(5))
            .await
            .unwrap(),
        Some(second)
    );
}

/// A restore that never loads (no rounds are played, so no round end ever
/// checks) is given up by the lifecycle sweep, and both views show it.
#[tokio::test]
async fn test_sweep_gives_up_a_restore_that_never_loads() {
    let (mut app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(&app, &state, json!({})).await;
    let server_id = create_server(&app, "Warmup box").await;
    let agent = connect_agent(&mut app, &server_id, ok_script()).await;
    let reservation = reserve(&state, &s, "Warmup box", ReservationStatus::Live).await;
    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": s.sub.player_id }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    upload_backup(
        &app,
        reservation.matchzy_id,
        3,
        &[&steam_for(1), &steam_for(2)],
        &[&steam_for(3), &steam_for(4)],
    )
    .await;
    let response = app
        .post_json(
            &format!("/v1/matches/{}/server/restore", s.match_id),
            &json!({}),
        )
        .await;
    response.assert_status(StatusCode::OK);
    substitution_flow::sweep_substitution_reapplies(&state).await;
    assert!(
        reapply_status(&app, &s).await["gave_up_at"].is_null(),
        "not overdue yet"
    );

    sqlx::query(
        "UPDATE server_reservations SET substitutions_reapply_since = NOW() - INTERVAL '31 minutes' \
         WHERE id = $1",
    )
    .bind(reservation.id.as_uuid())
    .execute(app.pool())
    .await
    .unwrap();
    substitution_flow::sweep_substitution_reapplies(&state).await;
    let status = reapply_status(&app, &s).await;
    assert!(status["gave_up_at"].is_string(), "{status}");
    assert!(status["pending_since"].is_null(), "{status}");
    assert!(
        status["note"].as_str().unwrap().contains("never reported"),
        "{status}"
    );
    let diagnostics: Value = app
        .get_auth(&format!(
            "/v1/admin/tournaments/{}/matches/{}/diagnostics",
            s.fx.tournament_id, s.match_id
        ))
        .await
        .json();
    assert!(
        diagnostics
            .to_string()
            .contains("substitutions_reapply_failed"),
        "{diagnostics}"
    );
    assert!(agent.commands("roster_edit").len() <= 1);
    agent.close().await;
}

/// Once the reservation is over its server may host another match, so the
/// sweep must not send it a roster edit for an outstanding re-apply: the
/// re-apply is closed quietly instead.
#[tokio::test]
async fn test_sweep_never_edits_the_roster_of_a_finished_reservation() {
    let (mut app, state) = TestApp::new_with_gameserver_and_state().await;
    let s = setup(&app, &state, json!({})).await;
    let server_id = create_server(&app, "Finished box").await;
    let agent = connect_agent(&mut app, &server_id, ok_script()).await;
    let reservation = reserve(&state, &s, "Finished box", ReservationStatus::Live).await;
    let (status, body) = add_sub(
        &app,
        &s.match_id,
        json!({ "player_in_id": s.sub.player_id }),
        &s.fx.team_a.captain.token,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    upload_backup(
        &app,
        reservation.matchzy_id,
        3,
        &[&steam_for(1), &steam_for(2)],
        &[&steam_for(3), &steam_for(4)],
    )
    .await;
    app.post_json(
        &format!("/v1/matches/{}/server/restore", s.match_id),
        &json!({}),
    )
    .await
    .assert_status(StatusCode::OK);
    // MatchZy reported the restore loaded, but the re-apply never got
    // confirmed, and then the match ended.
    let repo = &state.server_reservation_repo;
    // upload_backup above is map 0, round 3.
    repo.mark_substitutions_reapply_loaded(reservation.id, Some(0), Some(3))
        .await
        .unwrap()
        .expect("matched");
    repo.set_status(reservation.id, ReservationStatus::Completed)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE server_reservations SET substitutions_reapply_since = NOW() - INTERVAL '31 minutes' \
         WHERE id = $1",
    )
    .bind(reservation.id.as_uuid())
    .execute(app.pool())
    .await
    .unwrap();

    let edits_before = agent.commands("roster_edit").len();
    substitution_flow::sweep_substitution_reapplies(&state).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        agent.commands("roster_edit").len(),
        edits_before,
        "no roster edit may reach a server after its reservation ended"
    );
    let after = repo
        .substitutions_reapply(reservation.id)
        .await
        .unwrap()
        .unwrap();
    assert!(after.since.is_none(), "the re-apply is closed");
    assert!(after.gave_up_at.is_none(), "closed quietly, not given up");
    agent.close().await;
}
