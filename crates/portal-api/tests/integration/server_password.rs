//! Live `sv_password` verification and re-apply
//! (docs/server-console-design.md §5.6): the heartbeat verdict, the
//! automatic re-apply's rate limit and cap, old agents, and the admin
//! break-glass endpoint.
//!
//! The "server" is a [`FakeAgent`] connected over the dev-auth WebSocket.

use crate::common::TestApp;
use crate::common::agent::{DROP_CONNECTION, FakeAgent, NO_REPLY, Script, wait_for};
use crate::tournaments::create_tournament_with_matches;
use axum::http::StatusCode;
use chrono::{Duration, Utc};
use portal_api::state::AppState;
use portal_core::ids::{ServerReservationId, TournamentMatchId};
use portal_core::types::ReservationStatus;
use portal_domain::entities::ServerReservation;
use portal_domain::repositories::{CreateServerReservation, ServerReservationRepository};
use portal_domain::services::game_server::hash_token;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;

const PASSWORD: &str = "pw23456789";

fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

async fn create_server(app: &TestApp, name: &str) -> String {
    let game_id = portal_test::helpers::get_game_id(app.pool(), "cs2")
        .await
        .to_string();
    let response = app
        .post_json(
            "/v1/admin/game-servers",
            &json!({
                "name": name, "game_id": game_id, "ip_address": "203.0.113.20",
                "port": 27015, "region": "eu-west"
            }),
        )
        .await;
    response.assert_status(StatusCode::CREATED);
    let body: Value = response.json();
    body["data"]["id"].as_str().unwrap().to_string()
}

/// Answers `set_password` the way agent 0.4.0 does after a good read-back.
fn agent_040_script() -> Script {
    Arc::new(|line: &str| match line {
        "set_password" => (true, r#"{"applied":true,"verified":true}"#.to_string()),
        other => (true, format!("ran: {other}")),
    })
}

/// Answers every non-`exec` verb it does not know the way agent 0.3.0 does.
fn agent_030_script() -> Script {
    Arc::new(|line: &str| match line {
        "set_password" => (false, "unknown command: set_password".to_string()),
        other => (true, format!("ran: {other}")),
    })
}

/// One heartbeat. `sha` is `None` for an agent that does not send the
/// field, `Some(Value::Null)` for "could not read it".
async fn heartbeat(agent: &FakeAgent, version: &str, sha: Option<Value>) {
    let mut frame = json!({
        "type": "heartbeat", "agent_version": version, "rcon_ok": true,
        "get5_status": { "gamestate": "none" },
    });
    if let Some(sha) = sha {
        frame["sv_password_sha256"] = sha;
    }
    agent.send(frame).await;
}

/// Connect an agent and wait until the portal sees it.
async fn connect_agent(
    app: &mut TestApp,
    server_id: &str,
    script: Script,
    version: &str,
) -> FakeAgent {
    let addr = app.start_server().await;
    let agent = FakeAgent::connect(addr, server_id, script).await;
    heartbeat(&agent, version, None).await;
    let uri = format!("/v1/admin/game-servers/{server_id}");
    wait_for(10, || async {
        let body: Value = app.get_auth(&uri).await.json();
        (body["data"]["agent_connected"] == true && body["data"]["agent_version"] == version)
            .then_some(())
    })
    .await;
    agent
}

/// A reservation on the server, moved to `status` (`pending` is where
/// allocation leaves it).
async fn reserve(
    app: &TestApp,
    state: &AppState,
    server_id: &str,
    slug: &str,
    status: ReservationStatus,
) -> ServerReservation {
    let (tournament_id, match_id, _r1, _r2) = create_tournament_with_matches(app, slug).await;
    let game_id = portal_test::helpers::get_game_id(app.pool(), "cs2").await;
    let reservation = state
        .server_reservation_repo
        .create_pending(CreateServerReservation {
            id: ServerReservationId::new(),
            match_id: match_id.parse::<TournamentMatchId>().unwrap(),
            kind: portal_core::types::ReservationKind::Match,
            connect_password: PASSWORD.into(),
            gotv_password: None,
            config_token_hash: hash_token("cfg"),
            event_token_hash: hash_token("evt"),
            config_token_expires_at: Utc::now() + Duration::minutes(15),
        })
        .await
        .unwrap();
    let (reservation, _server) = state
        .server_reservation_repo
        .allocate(
            reservation.id,
            game_id.into(),
            tournament_id.parse().unwrap(),
            None,
            Utc::now() - Duration::seconds(90),
            Utc::now(),
            None,
            false,
        )
        .await
        .unwrap()
        .expect("the idle server is allocatable");
    assert_eq!(
        reservation.server_id.map(|s| s.to_string()).as_deref(),
        Some(server_id)
    );
    if status != ReservationStatus::Pending {
        state
            .server_reservation_repo
            .set_status(reservation.id, status)
            .await
            .unwrap();
    }
    reload(state, &reservation).await
}

async fn reload(state: &AppState, r: &ServerReservation) -> ServerReservation {
    state
        .server_reservation_repo
        .find_by_id(r.id)
        .await
        .unwrap()
        .unwrap()
}

/// A heartbeat whose `get5_status` names MatchZy match `matchid`.
async fn heartbeat_for_match(agent: &FakeAgent, version: &str, matchid: i64, sha: &str) {
    agent
        .send(json!({
            "type": "heartbeat", "agent_version": version, "rcon_ok": true,
            "get5_status": { "gamestate": "live", "matchid": matchid.to_string() },
            "sv_password_sha256": sha,
        }))
        .await;
}

/// Wait until every frame sent so far has been handled: frames on one
/// socket are handled in order, so once a later heartbeat (an unreadable
/// password, which changes no verdict) shows its version, the earlier
/// ones are done.
async fn barrier(app: &TestApp, agent: &FakeAgent, server_id: &str, version: &str) {
    heartbeat(agent, version, Some(Value::Null)).await;
    wait_for(10, || async {
        (admin_server(app, server_id).await["agent_version"] == version).then_some(())
    })
    .await;
}

/// A mismatch confirmed: the first of two readings in a row only arms it,
/// the second becomes the verdict.
async fn mismatch_confirmed(
    agent: &FakeAgent,
    state: &AppState,
    r: &ServerReservation,
    sha: &str,
) -> ServerReservation {
    heartbeat(agent, "0.4.0", Some(json!(sha))).await;
    heartbeat_judged(agent, state, r, sha).await
}

/// Send a heartbeat and wait until the portal has recorded a verdict newer
/// than the one before it.
async fn heartbeat_judged(
    agent: &FakeAgent,
    state: &AppState,
    r: &ServerReservation,
    sha: &str,
) -> ServerReservation {
    let before = reload(state, r).await.password_check.checked_at;
    heartbeat(agent, "0.4.0", Some(json!(sha))).await;
    wait_for(10, || async {
        let now = reload(state, r).await;
        (now.password_check.checked_at.is_some() && now.password_check.checked_at != before)
            .then_some(now)
    })
    .await
}

/// Give a spawned re-apply time to have reached the agent, if one was
/// (wrongly) started.
async fn settle() {
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
}

async fn admin_server(app: &TestApp, server_id: &str) -> Value {
    let body: Value = app
        .get_auth(&format!("/v1/admin/game-servers/{server_id}"))
        .await
        .json();
    body["data"].clone()
}

async fn history(app: &TestApp, server_id: &str) -> Vec<Value> {
    let response = app
        .get_auth(&format!(
            "/v1/admin/game-servers/{server_id}/console/history?limit=50"
        ))
        .await;
    response.assert_status(StatusCode::OK);
    let body: Value = response.json();
    body["data"].as_array().cloned().unwrap_or_default()
}

/// Neither the password nor its fingerprint appears anywhere in `body`.
fn assert_no_secret(body: &Value) {
    let text = body.to_string();
    assert!(!text.contains(PASSWORD), "password leaked: {text}");
    assert!(
        !text.contains(&sha256_hex(PASSWORD)),
        "fingerprint leaked: {text}"
    );
}

async fn sql(app: &TestApp, r: &ServerReservation, set: &str) {
    sqlx::query(&format!(
        "UPDATE server_reservations SET {set} WHERE id = $1"
    ))
    .bind(r.id.as_uuid())
    .execute(app.pool())
    .await
    .unwrap();
}

async fn set_fix_state(app: &TestApp, r: &ServerReservation, attempts: i32, ago_secs: i64) {
    sqlx::query(
        "UPDATE server_reservations SET password_fix_attempts = $2, \
         password_last_fix_at = NOW() - make_interval(secs => $3) WHERE id = $1",
    )
    .bind(r.id.as_uuid())
    .bind(attempts)
    .bind(ago_secs as f64)
    .execute(app.pool())
    .await
    .unwrap();
}

// =============================================================================
// Heartbeat verdict and auto-fix
// =============================================================================

#[tokio::test]
async fn test_matching_heartbeat_reads_ok_and_sends_nothing() {
    let mut app = TestApp::new_with_agent_dev_auth().await;
    let state = AppState::new(app.pool().clone(), "test-jwt-secret").await;
    let server_id = create_server(&app, "Password ok").await;
    let agent = connect_agent(&mut app, &server_id, agent_040_script(), "0.4.0").await;
    let r = reserve(&app, &state, &server_id, "pw-ok", ReservationStatus::Live).await;

    // Before any verdict a 0.4.0 agent reads as unknown.
    let server = admin_server(&app, &server_id).await;
    assert_eq!(server["password_check"]["state"], "unknown", "{server}");
    assert_eq!(server["password_check"]["reservation_id"], r.id.to_string());

    let r = heartbeat_judged(&agent, &state, &r, &sha256_hex(PASSWORD)).await;
    assert_eq!(r.password_check.ok, Some(true));
    assert_eq!(r.password_check.fix_attempts, 0);
    assert!(r.password_check.mismatch_since.is_none());
    // An uppercase report is the same fingerprint.
    let r = heartbeat_judged(&agent, &state, &r, &sha256_hex(PASSWORD).to_uppercase()).await;
    assert_eq!(r.password_check.ok, Some(true));
    settle().await;
    assert!(agent.commands("set_password").is_empty());

    let server = admin_server(&app, &server_id).await;
    let check = &server["password_check"];
    assert_eq!(check["state"], "ok", "{server}");
    assert!(check["checked_at"].is_string());
    assert!(check["mismatch_since"].is_null());
    assert_eq!(check["fix_attempts"], 0);
    assert_no_secret(&server);

    let list: Value = app.get_auth("/v1/admin/game-servers").await.json();
    let row = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == server_id)
        .unwrap()
        .clone();
    assert_eq!(row["password_check"]["state"], "ok");
    assert_no_secret(&list);

    let snap: Value = app
        .get_auth(&format!("/v1/admin/game-servers/{server_id}/console"))
        .await
        .json();
    assert_eq!(snap["data"]["password_check"]["state"], "ok", "{snap}");
    assert_no_secret(&snap);

    agent.close().await;
}

#[tokio::test]
async fn test_mismatch_is_fixed_once_per_minute_at_most_five_times() {
    let mut app = TestApp::new_with_agent_dev_auth().await;
    let state = AppState::new(app.pool().clone(), "test-jwt-secret").await;
    let server_id = create_server(&app, "Password drift").await;
    let agent = connect_agent(&mut app, &server_id, agent_040_script(), "0.4.0").await;
    let r = reserve(
        &app,
        &state,
        &server_id,
        "pw-drift",
        ReservationStatus::Live,
    )
    .await;
    let default_pw = sha256_hex("box-default");

    // First confirmed mismatch: flagged, and exactly one set_password with
    // the reservation's password.
    let r = mismatch_confirmed(&agent, &state, &r, &default_pw).await;
    assert_eq!(r.password_check.ok, Some(false));
    let since = r.password_check.mismatch_since.expect("mismatch_since");
    let sent = agent.wait_for_commands("set_password", 1).await;
    assert_eq!(sent[0]["args"], json!({ "password": PASSWORD }));
    let r = reload(&state, &r).await;
    assert_eq!(r.password_check.fix_attempts, 1);
    assert!(r.password_check.last_fix_at.is_some());

    // Still wrong 30 s later (well, now): the minute has not passed.
    let r = heartbeat_judged(&agent, &state, &r, &default_pw).await;
    settle().await;
    assert_eq!(agent.commands("set_password").len(), 1, "rate limited");
    assert_eq!(
        r.password_check.mismatch_since,
        Some(since),
        "same mismatch"
    );
    assert_eq!(r.password_check.fix_attempts, 1);

    // A minute on: the second attempt goes out.
    set_fix_state(&app, &r, 1, 61).await;
    let r = heartbeat_judged(&agent, &state, &r, &default_pw).await;
    agent.wait_for_commands("set_password", 2).await;
    let r = reload(&state, &r).await;
    assert_eq!(r.password_check.fix_attempts, 2);

    // Five made: no more, however long it has been.
    set_fix_state(&app, &r, 5, 3600).await;
    let r = heartbeat_judged(&agent, &state, &r, &default_pw).await;
    settle().await;
    assert_eq!(agent.commands("set_password").len(), 2, "capped");
    assert_eq!(r.password_check.fix_attempts, 5);
    let server = admin_server(&app, &server_id).await;
    assert_eq!(server["password_check"]["state"], "mismatch", "{server}");
    assert_eq!(server["password_check"]["fix_attempts"], 5);
    assert!(server["password_check"]["mismatch_since"].is_string());
    assert_no_secret(&server);

    // Each automatic attempt is audited, masked, with no admin.
    let rows = history(&app, &server_id).await;
    let fixes: Vec<&Value> = rows
        .iter()
        .filter(|r| r["kind"] == "set_password")
        .collect();
    assert_eq!(fixes.len(), 2, "{rows:?}");
    for row in &fixes {
        assert_eq!(row["command"], "sv_password ****");
        assert!(row["admin_user_id"].is_null(), "{row}");
        assert!(row["admin_username"].is_null(), "{row}");
        assert_eq!(row["ok"], true);
        assert_eq!(row["reservation_id"], r.id.to_string());
    }
    assert_no_secret(&Value::Array(rows));

    // It matches again: verdict ok at once; the run resets only once the
    // match has held for three heartbeats.
    let r = heartbeat_judged(&agent, &state, &r, &sha256_hex(PASSWORD)).await;
    assert_eq!(r.password_check.ok, Some(true));
    assert!(r.password_check.mismatch_since.is_none());
    assert_eq!(r.password_check.fix_attempts, 5, "one match proves little");
    let r = heartbeat_judged(&agent, &state, &r, &sha256_hex(PASSWORD)).await;
    assert_eq!(r.password_check.fix_attempts, 5);
    let r = heartbeat_judged(&agent, &state, &r, &sha256_hex(PASSWORD)).await;
    assert_eq!(r.password_check.fix_attempts, 0, "held: run reset");
    assert_eq!(r.password_check.fix_total, 2, "the total never resets");

    // A fresh mismatch after that starts a new run (the last fix is long
    // past).
    set_fix_state(&app, &r, 0, 3600).await;
    let r = mismatch_confirmed(&agent, &state, &r, &default_pw).await;
    agent.wait_for_commands("set_password", 3).await;
    assert!(r.password_check.mismatch_since.unwrap() > since);

    agent.close().await;
}

#[tokio::test]
async fn test_a_queued_reservation_is_not_judged() {
    let mut app = TestApp::new_with_agent_dev_auth().await;
    let state = AppState::new(app.pool().clone(), "test-jwt-secret").await;
    let server_id = create_server(&app, "Password pending").await;
    let agent = connect_agent(&mut app, &server_id, agent_040_script(), "0.4.0").await;
    let r = reserve(
        &app,
        &state,
        &server_id,
        "pw-pending",
        ReservationStatus::Pending,
    )
    .await;

    heartbeat(&agent, "0.4.0", Some(json!(sha256_hex("box-default")))).await;
    // A later frame on the same socket is handled after this one.
    heartbeat(&agent, "0.4.1", Some(json!(sha256_hex("box-default")))).await;
    wait_for(10, || async {
        (admin_server(&app, &server_id).await["agent_version"] == "0.4.1").then_some(())
    })
    .await;
    settle().await;
    let r = reload(&state, &r).await;
    assert!(r.password_check.checked_at.is_none());
    assert!(agent.commands("set_password").is_empty());

    agent.close().await;
}

#[tokio::test]
async fn test_an_old_agent_is_unsupported_and_left_alone() {
    let mut app = TestApp::new_with_agent_dev_auth().await;
    let state = AppState::new(app.pool().clone(), "test-jwt-secret").await;
    let server_id = create_server(&app, "Password old agent").await;
    let agent = connect_agent(&mut app, &server_id, agent_030_script(), "0.3.0").await;
    let r = reserve(&app, &state, &server_id, "pw-old", ReservationStatus::Live).await;

    // Several heartbeats without the field.
    for _ in 0..3 {
        heartbeat(&agent, "0.3.0", None).await;
    }
    heartbeat(&agent, "0.3.1", None).await;
    wait_for(10, || async {
        (admin_server(&app, &server_id).await["agent_version"] == "0.3.1").then_some(())
    })
    .await;
    settle().await;
    assert!(
        agent.commands("set_password").is_empty(),
        "no auto-fix spam"
    );
    let r = reload(&state, &r).await;
    assert!(r.password_check.ok.is_none());
    let server = admin_server(&app, &server_id).await;
    assert_eq!(server["password_check"]["state"], "unsupported", "{server}");

    // The break-glass refuses up front, without sending anything.
    let response = app
        .post_auth(&format!(
            "/v1/admin/game-servers/{server_id}/password/reapply"
        ))
        .await;
    response.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = response.json();
    assert!(body["detail"].as_str().unwrap().contains("0.4.0"), "{body}");
    assert!(agent.commands("set_password").is_empty());

    // An agent whose version does not parse is tried, and its refusal of
    // the verb reads the same way.
    heartbeat(&agent, "dev-build", None).await;
    wait_for(10, || async {
        (admin_server(&app, &server_id).await["agent_version"] == "dev-build").then_some(())
    })
    .await;
    assert_eq!(
        admin_server(&app, &server_id).await["password_check"]["state"],
        "unknown"
    );
    let response = app
        .post_auth(&format!(
            "/v1/admin/game-servers/{server_id}/password/reapply"
        ))
        .await;
    response.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(agent.commands("set_password").len(), 1);

    agent.close().await;
}

#[tokio::test]
async fn test_an_unreadable_password_keeps_the_last_verdict() {
    let mut app = TestApp::new_with_agent_dev_auth().await;
    let state = AppState::new(app.pool().clone(), "test-jwt-secret").await;
    let server_id = create_server(&app, "Password unreadable").await;
    let agent = connect_agent(&mut app, &server_id, agent_040_script(), "0.4.0").await;
    let r = reserve(
        &app,
        &state,
        &server_id,
        "pw-null",
        ReservationStatus::Ready,
    )
    .await;

    let r = heartbeat_judged(&agent, &state, &r, &sha256_hex(PASSWORD)).await;
    let checked = r.password_check.checked_at;
    heartbeat(&agent, "0.4.0", Some(Value::Null)).await;
    heartbeat(&agent, "0.4.1", Some(Value::Null)).await;
    wait_for(10, || async {
        (admin_server(&app, &server_id).await["agent_version"] == "0.4.1").then_some(())
    })
    .await;
    settle().await;
    let r = reload(&state, &r).await;
    assert_eq!(r.password_check.ok, Some(true));
    assert_eq!(r.password_check.checked_at, checked);
    assert!(agent.commands("set_password").is_empty());

    agent.close().await;
}

// =============================================================================
// Break-glass endpoint
// =============================================================================

#[tokio::test]
async fn test_reapply_sends_the_reservation_password_and_audits_it() {
    let mut app = TestApp::new_with_agent_dev_auth().await;
    let state = AppState::new(app.pool().clone(), "test-jwt-secret").await;
    let server_id = create_server(&app, "Password reapply").await;
    let agent = connect_agent(&mut app, &server_id, agent_040_script(), "0.4.0").await;
    let uri = format!("/v1/admin/game-servers/{server_id}/password/reapply");

    // No reservation: nothing to re-apply.
    let response = app.post_auth(&uri).await;
    response.assert_status(StatusCode::CONFLICT);

    // A queued one is not loaded yet either.
    let r = reserve(
        &app,
        &state,
        &server_id,
        "pw-reapply",
        ReservationStatus::Pending,
    )
    .await;
    let response = app.post_auth(&uri).await;
    response.assert_status(StatusCode::CONFLICT);
    assert!(agent.commands("set_password").is_empty());

    // Loaded, and drifted.
    state
        .server_reservation_repo
        .set_status(r.id, ReservationStatus::Live)
        .await
        .unwrap();
    set_fix_state(&app, &r, 5, 10).await;
    let r = mismatch_confirmed(&agent, &state, &r, &sha256_hex("box-default")).await;
    assert_eq!(r.password_check.ok, Some(false));

    let response = app.post_auth(&uri).await;
    response.assert_status(StatusCode::OK);
    let body: Value = response.json();
    let data = &body["data"];
    assert_eq!(data["applied"], true, "{body}");
    assert_eq!(data["verified"], true);
    assert!(data["error"].is_null());
    assert_eq!(data["password_check"]["state"], "ok");
    assert_eq!(data["password_check"]["fix_attempts"], 0);
    assert!(data["password_check"]["last_fix_at"].is_string());
    assert!(data["password_check"]["mismatch_since"].is_null());
    assert_no_secret(&body);

    let sent = agent.commands("set_password");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["args"], json!({ "password": PASSWORD }));

    let rows = history(&app, &server_id).await;
    let row = rows
        .iter()
        .find(|r| r["kind"] == "set_password")
        .expect("audited");
    assert_eq!(row["command"], "sv_password ****");
    assert!(row["admin_user_id"].is_string(), "{row}");
    assert!(row["admin_username"].is_string(), "{row}");
    assert_eq!(row["reservation_id"], r.id.to_string());
    assert_no_secret(&Value::Array(rows));

    // Offline agent: 409, nothing sent.
    agent.close().await;
    // (Nothing below may reach the agent: it is gone.)
    wait_for(10, || async {
        (admin_server(&app, &server_id).await["agent_connected"] == false).then_some(())
    })
    .await;
    let response = app.post_auth(&uri).await;
    response.assert_status(StatusCode::CONFLICT);
}

#[tokio::test]
async fn test_reapply_reports_an_unverified_read_back() {
    let mut app = TestApp::new_with_agent_dev_auth().await;
    let state = AppState::new(app.pool().clone(), "test-jwt-secret").await;
    let server_id = create_server(&app, "Password unverified").await;
    let script: Script = Arc::new(|line: &str| match line {
        "set_password" => (true, r#"{"applied":true,"verified":null}"#.to_string()),
        other => (true, format!("ran: {other}")),
    });
    let agent = connect_agent(&mut app, &server_id, script, "0.4.0").await;
    let r = reserve(
        &app,
        &state,
        &server_id,
        "pw-unverified",
        ReservationStatus::Configuring,
    )
    .await;

    let response = app
        .post_auth(&format!(
            "/v1/admin/game-servers/{server_id}/password/reapply"
        ))
        .await;
    response.assert_status(StatusCode::OK);
    let body: Value = response.json();
    assert_eq!(body["data"]["applied"], true, "{body}");
    assert!(body["data"]["verified"].is_null());
    // No verdict recorded from an inconclusive read-back; the re-apply is.
    assert_eq!(body["data"]["password_check"]["state"], "unknown");
    assert!(body["data"]["password_check"]["last_fix_at"].is_string());
    let r = reload(&state, &r).await;
    assert!(r.password_check.ok.is_none());
    assert_eq!(
        r.password_check.fix_attempts, 0,
        "admin re-applies are not counted"
    );

    agent.close().await;
}

#[tokio::test]
async fn test_reapply_needs_servers_manage() {
    let mut app = TestApp::new_with_agent_dev_auth().await;
    let state = AppState::new(app.pool().clone(), "test-jwt-secret").await;
    let server_id = create_server(&app, "Password perms").await;
    let agent = connect_agent(&mut app, &server_id, agent_040_script(), "0.4.0").await;
    reserve(
        &app,
        &state,
        &server_id,
        "pw-perms",
        ReservationStatus::Live,
    )
    .await;

    let response = app
        .post_json_no_auth(
            "/v1/auth/register",
            &json!({
                "username": "pw_noperm", "email": "pw_noperm@example.com",
                "password": "SecurePass123!", "display_name": "pw_noperm"
            }),
        )
        .await;
    response.assert_status(StatusCode::CREATED);
    let body: Value = response.json();
    let token = body["data"]["access_token"].as_str().unwrap().to_string();

    let uri = format!("/v1/admin/game-servers/{server_id}/password/reapply");
    let response = app.post_with_token(&uri, &token).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    let response = app.post_json_no_auth(&uri, &json!({})).await;
    assert_eq!(response.status, StatusCode::UNAUTHORIZED);
    settle().await;
    assert!(agent.commands("set_password").is_empty());

    agent.close().await;
}

// =============================================================================
// Review fixes: confirmation, grace, foreign matches, caps, staleness
// =============================================================================

#[tokio::test]
async fn test_a_reverting_password_hits_the_lifetime_cap() {
    let mut app = TestApp::new_with_agent_dev_auth().await;
    let state = AppState::new(app.pool().clone(), "test-jwt-secret").await;
    let server_id = create_server(&app, "Password flapping").await;
    let agent = connect_agent(&mut app, &server_id, agent_040_script(), "0.4.0").await;
    let r = reserve(&app, &state, &server_id, "pw-flap", ReservationStatus::Live).await;
    let default_pw = sha256_hex("box-default");

    // A single stray mismatch is not acted on.
    heartbeat(&agent, "0.4.0", Some(json!(default_pw))).await;
    barrier(&app, &agent, &server_id, "0.4.1").await;
    settle().await;
    let r = reload(&state, &r).await;
    assert!(r.password_check.ok.is_none(), "unconfirmed: still unknown");
    assert!(r.password_check.checked_at.is_none());
    assert_eq!(r.password_check.mismatch_streak, 1);
    assert!(agent.commands("set_password").is_empty());
    // A match in between breaks the streak.
    let r = heartbeat_judged(&agent, &state, &r, &sha256_hex(PASSWORD)).await;
    assert_eq!(r.password_check.ok, Some(true));
    assert_eq!(r.password_check.mismatch_streak, 0);
    heartbeat(&agent, "0.4.0", Some(json!(default_pw))).await;
    barrier(&app, &agent, &server_id, "0.4.2").await;
    let r = reload(&state, &r).await;
    assert_eq!(
        r.password_check.ok,
        Some(true),
        "one reading is not a verdict"
    );

    // Reverting after each fix, the run never resets, and the lifetime
    // total stops it for good at 20 however the run stands.
    sql(
        &app,
        &r,
        "password_fix_total = 19, password_fix_attempts = 0, \
         password_last_fix_at = NOW() - INTERVAL '1 hour'",
    )
    .await;
    let r = heartbeat_judged(&agent, &state, &r, &default_pw).await;
    assert_eq!(r.password_check.ok, Some(false));
    agent.wait_for_commands("set_password", 1).await;
    let r = reload(&state, &r).await;
    assert_eq!(r.password_check.fix_total, 20);
    sql(
        &app,
        &r,
        "password_fix_attempts = 0, \
         password_last_fix_at = NOW() - INTERVAL '1 hour'",
    )
    .await;
    let r = heartbeat_judged(&agent, &state, &r, &default_pw).await;
    settle().await;
    assert_eq!(agent.commands("set_password").len(), 1, "lifetime cap");
    assert_eq!(r.password_check.fix_total, 20);
    let server = admin_server(&app, &server_id).await;
    assert_eq!(server["password_check"]["state"], "mismatch", "{server}");
    assert_eq!(server["password_check"]["fix_total"], 20);

    agent.close().await;
}

#[tokio::test]
async fn test_configuring_is_judged_only_after_the_config_was_applied() {
    let mut app = TestApp::new_with_agent_dev_auth().await;
    let state = AppState::new(app.pool().clone(), "test-jwt-secret").await;
    let server_id = create_server(&app, "Password configuring").await;
    let agent = connect_agent(&mut app, &server_id, agent_040_script(), "0.4.0").await;
    let r = reserve(
        &app,
        &state,
        &server_id,
        "pw-configuring",
        ReservationStatus::Configuring,
    )
    .await;
    let default_pw = sha256_hex("box-default");

    // load_match acked, config not fetched yet: the box default is live,
    // and that is expected.
    for _ in 0..3 {
        heartbeat(&agent, "0.4.0", Some(json!(default_pw))).await;
    }
    barrier(&app, &agent, &server_id, "0.4.1").await;
    // Fetched just now: still inside the grace.
    sql(&app, &r, "config_fetched_at = NOW()").await;
    for _ in 0..3 {
        heartbeat(&agent, "0.4.0", Some(json!(default_pw))).await;
    }
    barrier(&app, &agent, &server_id, "0.4.2").await;
    settle().await;
    let r = reload(&state, &r).await;
    assert!(r.password_check.ok.is_none());
    assert!(r.password_check.checked_at.is_none());
    assert_eq!(r.password_check.mismatch_streak, 0, "not even counted");
    assert!(agent.commands("set_password").is_empty());
    assert_eq!(
        admin_server(&app, &server_id).await["password_check"]["state"],
        "unknown"
    );

    // Past the grace: judged, confirmed on the second reading, fixed.
    sql(
        &app,
        &r,
        "config_fetched_at = NOW() - INTERVAL '20 seconds'",
    )
    .await;
    heartbeat(&agent, "0.4.0", Some(json!(default_pw))).await;
    barrier(&app, &agent, &server_id, "0.4.3").await;
    settle().await;
    assert!(reload(&state, &r).await.password_check.ok.is_none());
    assert!(agent.commands("set_password").is_empty());
    let r = heartbeat_judged(&agent, &state, &r, &default_pw).await;
    assert_eq!(r.password_check.ok, Some(false));
    agent.wait_for_commands("set_password", 1).await;

    agent.close().await;
}

#[tokio::test]
async fn test_a_heartbeat_for_another_match_is_not_judged() {
    let mut app = TestApp::new_with_agent_dev_auth().await;
    let state = AppState::new(app.pool().clone(), "test-jwt-secret").await;
    let server_id = create_server(&app, "Password foreign match").await;
    let agent = connect_agent(&mut app, &server_id, agent_040_script(), "0.4.0").await;
    let r = reserve(
        &app,
        &state,
        &server_id,
        "pw-foreign",
        ReservationStatus::Live,
    )
    .await;
    let default_pw = sha256_hex("box-default");

    for _ in 0..3 {
        heartbeat_for_match(&agent, "0.4.0", r.matchzy_id + 1000, &default_pw).await;
    }
    barrier(&app, &agent, &server_id, "0.4.1").await;
    settle().await;
    let r = reload(&state, &r).await;
    assert!(r.password_check.ok.is_none());
    assert_eq!(r.password_check.mismatch_streak, 0);
    assert!(agent.commands("set_password").is_empty());

    // The reservation's own match: judged.
    heartbeat_for_match(&agent, "0.4.0", r.matchzy_id, &default_pw).await;
    heartbeat_for_match(&agent, "0.4.0", r.matchzy_id, &default_pw).await;
    barrier(&app, &agent, &server_id, "0.4.2").await;
    let r = reload(&state, &r).await;
    assert_eq!(r.password_check.ok, Some(false));
    agent.wait_for_commands("set_password", 1).await;

    agent.close().await;
}

#[tokio::test]
async fn test_an_agent_that_stops_reporting_clears_the_counters() {
    let mut app = TestApp::new_with_agent_dev_auth().await;
    let state = AppState::new(app.pool().clone(), "test-jwt-secret").await;
    let server_id = create_server(&app, "Password downgrade").await;
    let agent = connect_agent(&mut app, &server_id, agent_040_script(), "0.4.0").await;
    let r = reserve(
        &app,
        &state,
        &server_id,
        "pw-downgrade",
        ReservationStatus::Live,
    )
    .await;

    let r = mismatch_confirmed(&agent, &state, &r, &sha256_hex("box-default")).await;
    agent.wait_for_commands("set_password", 1).await;
    sql(&app, &r, "password_match_streak = 2").await;
    let r = reload(&state, &r).await;
    assert_eq!(r.password_check.fix_attempts, 1);

    // Downgraded: the field is gone.
    heartbeat(&agent, "0.3.0", None).await;
    wait_for(10, || async {
        let now = reload(&state, &r).await;
        (now.password_check.ok.is_none()).then_some(())
    })
    .await;
    let r = reload(&state, &r).await;
    assert!(r.password_check.mismatch_since.is_none());
    assert_eq!(r.password_check.fix_attempts, 0);
    assert_eq!(r.password_check.match_streak, 0);
    assert_eq!(r.password_check.mismatch_streak, 0);
    assert_eq!(r.password_check.fix_total, 1, "the lifetime total stays");

    agent.close().await;
}

#[tokio::test]
async fn test_a_stale_verdict_reads_unknown() {
    let mut app = TestApp::new_with_agent_dev_auth().await;
    let state = AppState::new(app.pool().clone(), "test-jwt-secret").await;
    let server_id = create_server(&app, "Password stale").await;
    let agent = connect_agent(&mut app, &server_id, agent_040_script(), "0.4.0").await;
    let r = reserve(
        &app,
        &state,
        &server_id,
        "pw-stale",
        ReservationStatus::Live,
    )
    .await;

    let r = heartbeat_judged(&agent, &state, &r, &sha256_hex(PASSWORD)).await;
    assert_eq!(
        admin_server(&app, &server_id).await["password_check"]["state"],
        "ok"
    );
    sql(
        &app,
        &r,
        "password_checked_at = NOW() - INTERVAL '120 seconds'",
    )
    .await;
    let server = admin_server(&app, &server_id).await;
    assert_eq!(server["password_check"]["state"], "unknown", "{server}");
    assert!(server["password_check"]["checked_at"].is_string());

    agent.close().await;
}

#[tokio::test]
async fn test_reapply_to_an_agent_that_drops_is_a_conflict() {
    let mut app = TestApp::new_with_agent_dev_auth().await;
    let state = AppState::new(app.pool().clone(), "test-jwt-secret").await;
    let server_id = create_server(&app, "Password drop").await;
    let script: Script = Arc::new(|line: &str| match line {
        "set_password" => (true, DROP_CONNECTION.to_string()),
        other => (true, format!("ran: {other}")),
    });
    let agent = connect_agent(&mut app, &server_id, script, "0.4.0").await;
    reserve(&app, &state, &server_id, "pw-drop", ReservationStatus::Live).await;

    let started = std::time::Instant::now();
    let response = app
        .post_auth(&format!(
            "/v1/admin/game-servers/{server_id}/password/reapply"
        ))
        .await;
    response.assert_status(StatusCode::CONFLICT);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(8),
        "a dropped socket fails at once, not at the command timeout"
    );
    let body: Value = response.json();
    let detail = body["detail"].as_str().unwrap();
    assert!(detail.contains("not connected"), "{body}");
    assert!(detail.contains("disconnected"), "{body}");
    assert_no_secret(&body);
    // Audited all the same.
    let rows = history(&app, &server_id).await;
    let row = rows
        .iter()
        .find(|r| r["kind"] == "set_password")
        .expect("audited");
    assert_eq!(row["ok"], false);

    agent.close().await;
}

#[tokio::test]
async fn test_reapply_the_agent_never_answers_is_reported_not_a_conflict() {
    // The agent took the frame and went silent: whether it ran is unknown,
    // so this is not "agent not connected" but a 200 with applied=false
    // and the timeout as the error.
    let mut app = TestApp::new_with_agent_dev_auth().await;
    let state = AppState::new(app.pool().clone(), "test-jwt-secret").await;
    let server_id = create_server(&app, "Password silent").await;
    let script: Script = Arc::new(|line: &str| match line {
        "set_password" => (true, NO_REPLY.to_string()),
        other => (true, format!("ran: {other}")),
    });
    let agent = connect_agent(&mut app, &server_id, script, "0.4.0").await;
    reserve(
        &app,
        &state,
        &server_id,
        "pw-silent",
        ReservationStatus::Live,
    )
    .await;

    let response = app
        .post_auth(&format!(
            "/v1/admin/game-servers/{server_id}/password/reapply"
        ))
        .await;
    response.assert_status(StatusCode::OK);
    let body: Value = response.json();
    assert_eq!(body["data"]["applied"], false, "{body}");
    assert!(
        body["data"]["error"]
            .as_str()
            .unwrap()
            .contains("did not answer"),
        "{body}"
    );
    assert_no_secret(&body);
    let rows = history(&app, &server_id).await;
    let row = rows
        .iter()
        .find(|r| r["kind"] == "set_password")
        .expect("audited");
    assert_eq!(row["ok"], false);
    assert_eq!(agent.commands("set_password").len(), 1);

    agent.close().await;
}

#[tokio::test]
async fn test_no_match_loaded_is_judged_but_not_re_applied() {
    let mut app = TestApp::new_with_agent_dev_auth().await;
    let state = AppState::new(app.pool().clone(), "test-jwt-secret").await;
    let server_id = create_server(&app, "Password no match").await;
    let agent = connect_agent(&mut app, &server_id, agent_040_script(), "0.4.0").await;
    let r = reserve(
        &app,
        &state,
        &server_id,
        "pw-nomatch",
        ReservationStatus::Live,
    )
    .await;

    // Restarted mid-reservation: MatchZy reports -1, the box default is
    // live. Judged (a mismatch), but set_password cannot help.
    heartbeat_for_match(&agent, "0.4.0", -1, &sha256_hex("box-default")).await;
    heartbeat_for_match(&agent, "0.4.0", -1, &sha256_hex("box-default")).await;
    barrier(&app, &agent, &server_id, "0.4.1").await;
    settle().await;
    let r = reload(&state, &r).await;
    assert_eq!(r.password_check.ok, Some(false));
    assert!(r.password_check.mismatch_since.is_some());
    assert!(agent.commands("set_password").is_empty(), "no re-apply");
    assert_eq!(r.password_check.fix_total, 0);

    // 0 reads the same; a match with no match loaded is still ok.
    heartbeat_for_match(&agent, "0.4.0", 0, &sha256_hex(PASSWORD)).await;
    barrier(&app, &agent, &server_id, "0.4.2").await;
    let r = reload(&state, &r).await;
    assert_eq!(r.password_check.ok, Some(true));
    heartbeat_for_match(&agent, "0.4.0", 0, &sha256_hex("box-default")).await;
    heartbeat_for_match(&agent, "0.4.0", 0, &sha256_hex("box-default")).await;
    barrier(&app, &agent, &server_id, "0.4.3").await;
    settle().await;
    assert_eq!(reload(&state, &r).await.password_check.ok, Some(false));
    assert!(agent.commands("set_password").is_empty());

    agent.close().await;
}

#[tokio::test]
async fn test_mismatch_readings_far_apart_do_not_confirm() {
    let mut app = TestApp::new_with_agent_dev_auth().await;
    let state = AppState::new(app.pool().clone(), "test-jwt-secret").await;
    let server_id = create_server(&app, "Password far apart").await;
    let agent = connect_agent(&mut app, &server_id, agent_040_script(), "0.4.0").await;
    let r = reserve(
        &app,
        &state,
        &server_id,
        "pw-apart",
        ReservationStatus::Live,
    )
    .await;
    let default_pw = sha256_hex("box-default");

    heartbeat(&agent, "0.4.0", Some(json!(default_pw))).await;
    barrier(&app, &agent, &server_id, "0.4.1").await;
    // The last reading was 100 s ago (RCON down since, say).
    sql(
        &app,
        &r,
        "password_mismatch_seen_at = NOW() - INTERVAL '100 seconds', \
         password_mismatch_armed_at = NOW() - INTERVAL '100 seconds'",
    )
    .await;
    heartbeat(&agent, "0.4.0", Some(json!(default_pw))).await;
    barrier(&app, &agent, &server_id, "0.4.2").await;
    settle().await;
    let r = reload(&state, &r).await;
    assert!(r.password_check.ok.is_none(), "not in a row: unconfirmed");
    assert_eq!(r.password_check.mismatch_streak, 1, "streak restarted");
    assert!(agent.commands("set_password").is_empty());

    agent.close().await;
}

#[tokio::test]
async fn test_a_confirmed_mismatch_dates_from_its_first_reading() {
    let mut app = TestApp::new_with_agent_dev_auth().await;
    let state = AppState::new(app.pool().clone(), "test-jwt-secret").await;
    let server_id = create_server(&app, "Password first seen").await;
    let agent = connect_agent(&mut app, &server_id, agent_040_script(), "0.4.0").await;
    let r = reserve(
        &app,
        &state,
        &server_id,
        "pw-first",
        ReservationStatus::Live,
    )
    .await;
    let default_pw = sha256_hex("box-default");

    heartbeat(&agent, "0.4.0", Some(json!(default_pw))).await;
    barrier(&app, &agent, &server_id, "0.4.1").await;
    // Pretend that first reading was 30 s ago.
    sql(
        &app,
        &r,
        "password_mismatch_seen_at = NOW() - INTERVAL '30 seconds', \
         password_mismatch_armed_at = NOW() - INTERVAL '30 seconds'",
    )
    .await;
    let r = heartbeat_judged(&agent, &state, &r, &default_pw).await;
    assert_eq!(r.password_check.ok, Some(false));
    let since = r.password_check.mismatch_since.unwrap();
    let checked = r.password_check.checked_at.unwrap();
    let lag = checked - since;
    assert!(
        lag >= Duration::seconds(29) && lag <= Duration::seconds(40),
        "mismatch_since is the first reading: {lag}"
    );

    agent.close().await;
}
