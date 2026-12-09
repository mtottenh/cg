//! Mapping a demo's teams to the match's sides (entities::demo_sides).
//!
//! The demo's team labels have no relation to participant order, so the
//! lineup materializer and the demo validator place players from evidence
//! keyed by Steam ID / player ID: the MatchZy config the server played,
//! substitutions, rosters as of the map, ad-hoc teams. These tests drive the
//! real repositories.

use crate::common::TestApp;
use crate::game_server_flow::{
    get_game_id_str, seed_allocated_reservation, seed_available_server, state_for,
};
use crate::tournaments::{create_test_player, create_tournament_with_matches};
use chrono::{DateTime, Duration, Utc};
use portal_api::state::AppState;
use portal_domain::entities::demo_validation::TeamSide;
use portal_domain::services::tournament::MatchDemoValidator;
use portal_test::prelude::*;
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

/// The match's (participant 1, participant 2) registrations.
async fn sides(app: &TestApp, match_id: &str) -> (Uuid, Uuid) {
    sqlx::query_as(
        "SELECT participant1_registration_id, participant2_registration_id \
         FROM tournament_matches WHERE id = $1::uuid",
    )
    .bind(match_id)
    .fetch_one(app.pool())
    .await
    .unwrap()
}

/// A team season (in its own season, so rosters never collide) with the
/// given members.
async fn team_season(app: &TestApp, members: &[Uuid]) -> Uuid {
    let unique = Uuid::new_v4().simple().to_string();
    let season = LeagueSeasonBuilder::new()
        .active()
        .slug(format!("dts-{}", &unique[..10]))
        .name(format!("DTS {}", &unique[..10]))
        .build_persisted(app.pool())
        .await;
    let (owner, _) = create_test_player(app, &format!("dts_owner_{}", &unique[..10])).await;
    let team = LeagueTeamBuilder::new()
        .league_id(season.league_id)
        .owner(owner)
        .name(format!("DTS Team {}", &unique[..10]))
        .tag(format!("D{}", &unique[..3]))
        .active()
        .build_persisted(app.pool())
        .await;
    let ts = LeagueTeamSeasonBuilder::new()
        .team_id(team.id)
        .season_id(season.id)
        .active()
        .build_persisted(app.pool())
        .await;
    for member in members {
        LeagueTeamMemberBuilder::new()
            .team_season_id(ts.id)
            .player_id(*member)
            .player()
            .active()
            .build_persisted(app.pool())
            .await;
    }
    ts.id
}

/// Turn a registration into a team registration for `ts`.
async fn make_team_registration(app: &TestApp, reg: Uuid, ts: Uuid) {
    sqlx::query(
        "UPDATE tournament_registrations SET team_season_id = $2, player_id = NULL WHERE id = $1",
    )
    .bind(reg)
    .bind(ts)
    .execute(app.pool())
    .await
    .unwrap();
}

async fn set_seat(
    app: &TestApp,
    ts: Uuid,
    player: Uuid,
    joined: DateTime<Utc>,
    left: Option<DateTime<Utc>>,
) {
    sqlx::query(
        "UPDATE league_team_members SET joined_at = $3, left_at = $4, \
         status = CASE WHEN $4::timestamptz IS NULL THEN 'active' ELSE 'left' END \
         WHERE team_season_id = $1 AND player_id = $2",
    )
    .bind(ts)
    .bind(player)
    .bind(joined)
    .bind(left)
    .execute(app.pool())
    .await
    .unwrap();
}

async fn players(app: &TestApp, prefix: &str, n: usize) -> Vec<Uuid> {
    let mut out = Vec::new();
    for i in 0..n {
        out.push(create_test_player(app, &format!("{prefix}_{i}")).await.1);
    }
    out
}

/// A parsed demo dated `at` with `team1`/`team2` metadata labels and the
/// given `(steam, label, account)` players.
async fn demo(
    app: &TestApp,
    file: &str,
    at: DateTime<Utc>,
    (team1, score1): (&str, i32),
    (team2, score2): (&str, i32),
    players: &[(String, &str, Option<Uuid>)],
) -> Uuid {
    let game_id = get_game_id(app.pool(), "cs2").await;
    let demo = DemoBuilder::new()
        .game_id(game_id)
        .file_name(file)
        .metadata(json!({
            "map_name": "de_dust2",
            "team1_name": team1,
            "team2_name": team2,
            "team1_score": score1,
            "team2_score": score2,
            "total_rounds": score1 + score2,
            "duration_seconds": 2400,
            "match_date": at.to_rfc3339(),
        }))
        .build_persisted(app.pool())
        .await;
    for (steam, label, account) in players {
        sqlx::query(
            "INSERT INTO demo_players (demo_id, steam_id, player_name, team_name, player_id) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(demo.id)
        .bind(steam)
        .bind(format!("p{steam}"))
        .bind(*label)
        .bind(*account)
        .execute(app.pool())
        .await
        .unwrap();
    }
    demo.id
}

/// A reservation of the match that went live with `config`.
async fn played_reservation(
    app: &TestApp,
    state: &AppState,
    tournament_id: &str,
    match_id: &str,
    config: Value,
) {
    let game_id = get_game_id_str(app).await;
    seed_available_server(state, &game_id, "Sides box").await;
    let (reservation, _) =
        seed_allocated_reservation(state, match_id, tournament_id, &game_id).await;
    sqlx::query(
        "UPDATE server_reservations SET match_config = $2, went_live_at = NOW() WHERE id = $1",
    )
    .bind(reservation.id.as_uuid())
    .bind(config)
    .execute(app.pool())
    .await
    .unwrap();
}

fn config(p1: Uuid, team1: &[String], p2: Uuid, team2: &[String]) -> Value {
    let roster = |steams: &[String]| -> Value {
        steams
            .iter()
            .map(|s| (s.clone(), json!("name")))
            .collect::<serde_json::Map<_, _>>()
            .into()
    };
    json!({
        "matchid": 5,
        "team1": { "id": p1.to_string(), "name": "One", "players": roster(team1) },
        "team2": { "id": p2.to_string(), "name": "Two", "players": roster(team2) },
    })
}

/// (registration, player, game, is_substitute, was_rostered) of every demo row.
async fn demo_rows(app: &TestApp, match_id: &str) -> Vec<(Uuid, Uuid, Option<i32>, bool, bool)> {
    sqlx::query_as(
        "SELECT ml.registration_id, mlp.player_id, mlp.game_number, mlp.is_substitute, \
                mlp.was_rostered
         FROM match_lineup_players mlp
         JOIN match_lineups ml ON ml.id = mlp.lineup_id
         WHERE ml.match_id = $1::uuid AND mlp.source = 'demo'
         ORDER BY mlp.game_number, ml.registration_id, mlp.player_id",
    )
    .bind(match_id)
    .fetch_all(app.pool())
    .await
    .unwrap()
}

async fn link(state: &AppState, demo: Uuid, match_id: &str, game: Option<i32>) {
    state
        .demo_service
        .link_to_match(
            portal_core::DemoId::from(demo),
            match_id.parse().unwrap(),
            game,
            portal_core::DemoLinkType::Manual,
            None,
        )
        .await
        .expect("link");
}

fn steams(prefix: &str, n: usize) -> Vec<String> {
    (0..n).map(|i| format!("7656119{prefix}{i:04}")).collect()
}

/// Match 5, map 1 (2026-12-06), as it happened: participant 2's group is
/// labelled `team_1` and listed first in the metadata. Kongu left
/// participant 2's roster weeks earlier, is rostered on a third team, and
/// was added on the server by a raw `matchzy_addplayer` — no substitution,
/// not in the config. He played with participant 2's players and must be in
/// participant 2's lineup. Participant 1's unlisted player likewise follows
/// his team. A rebuild moves stale rows and drops a stale unnumbered map.
#[tokio::test]
async fn test_match5_unrostered_sub_goes_to_the_side_he_played_for() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (tid, mid, _, _) = create_tournament_with_matches(&app, "dts-match5").await;
    let (p1, p2) = sides(&app, &mid).await;

    let ucr = players(&app, "dts5_ucr", 5).await;
    let nova = players(&app, "dts5_nova", 4).await;
    let (_, kongu) = create_test_player(&app, "dts5_kongu").await;
    let (_, kinder) = create_test_player(&app, "dts5_kinder").await;

    let ts1 = team_season(&app, &ucr).await;
    let mut nova_roster = nova.clone();
    nova_roster.push(kongu);
    let ts2 = team_season(&app, &nova_roster).await;
    make_team_registration(&app, p1, ts1).await;
    make_team_registration(&app, p2, ts2).await;
    let map_time = Utc::now() - Duration::hours(2);
    // Kongu left participant 2 eighteen days before, and is on another team.
    set_seat(
        &app,
        ts2,
        kongu,
        map_time - Duration::days(60),
        Some(map_time - Duration::days(18)),
    )
    .await;
    team_season(&app, &[kongu]).await;
    for (ts, ps) in [(ts1, &ucr), (ts2, &nova)] {
        for p in ps {
            set_seat(&app, ts, *p, map_time - Duration::days(60), None).await;
        }
    }

    let ucr_steam = steams("01", 5);
    let nova_steam = steams("02", 4);
    played_reservation(
        &app,
        &state,
        &tid,
        &mid,
        config(p1, &ucr_steam[..4], p2, &nova_steam),
    )
    .await;

    let mut demo_players: Vec<(String, &str, Option<Uuid>)> = Vec::new();
    for (s, p) in nova_steam.iter().zip(&nova) {
        demo_players.push((s.clone(), "team_1", Some(*p)));
    }
    demo_players.push(("76561197980210699".into(), "team_1", Some(kongu)));
    for (s, p) in ucr_steam.iter().zip(&ucr).take(4) {
        demo_players.push((s.clone(), "team_2", Some(*p)));
    }
    // Rostered on participant 1, but not in the config (joined late).
    demo_players.push(("76561198260852228".into(), "team_2", Some(kinder)));
    sqlx::query("INSERT INTO league_team_members (team_season_id, player_id, role, status, joined_at) VALUES ($1, $2, 'player', 'active', $3)")
        .bind(ts1)
        .bind(kinder)
        .bind(map_time - Duration::days(1))
        .execute(app.pool())
        .await
        .unwrap();

    let dust2 = demo(
        &app,
        "dts5_dust2.dem",
        map_time,
        ("team_1", 7),
        ("team_2", 13),
        &demo_players,
    )
    .await;

    // What the old label-order code left behind: Kongu on participant 1 for
    // map 1, and an unnumbered copy of the map.
    for (game, reg) in [(Some(1), p1), (None, p1)] {
        sqlx::query(
            "INSERT INTO match_lineups (match_id, registration_id, status, locked_at) \
             VALUES ($1::uuid, $2, 'locked', NOW()) ON CONFLICT DO NOTHING",
        )
        .bind(&mid)
        .bind(reg)
        .execute(app.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO match_lineup_players (lineup_id, player_id, source, game_number, is_substitute, was_rostered) \
             SELECT id, $3, 'demo', $4, true, false FROM match_lineups WHERE match_id = $1::uuid AND registration_id = $2",
        )
        .bind(&mid)
        .bind(reg)
        .bind(kongu)
        .bind(game)
        .execute(app.pool())
        .await
        .unwrap();
    }

    link(&state, dust2, &mid, Some(1)).await;
    let (maps, placed) = state
        .demo_service
        .rebuild_match_lineups(mid.parse().unwrap())
        .await
        .expect("rebuild");
    assert_eq!((maps, placed), (1, 10));

    let rows = demo_rows(&app, &mid).await;
    assert_eq!(rows.len(), 10, "{rows:?}");
    assert!(
        rows.iter().all(|r| r.2 == Some(1)),
        "the stale unnumbered map is gone: {rows:?}"
    );
    let row = |p: Uuid| rows.iter().find(|r| r.1 == p).copied().unwrap();
    assert_eq!(row(kongu).0, p2, "Kongu played for participant 2");
    assert!(
        row(kongu).3 && !row(kongu).4,
        "a substitute, not rostered at the time"
    );
    assert_eq!(
        row(kinder).0,
        p1,
        "an unlisted player follows his demo team"
    );
    assert!(!row(kinder).3 && row(kinder).4, "rostered on participant 1");
    for p in &nova {
        assert_eq!(row(*p).0, p2);
    }
    for p in &ucr[..4] {
        assert_eq!(row(*p).0, p1);
        assert!(row(*p).4);
    }
}

/// Roster membership is judged as of the map: a player who has since left
/// the roster is still `was_rostered` (not a substitute) on a rebuild.
#[tokio::test]
async fn test_rebuild_after_a_roster_change_keeps_the_roster_as_it_was() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (_tid, mid, _, _) = create_tournament_with_matches(&app, "dts-asof").await;
    let (p1, p2) = sides(&app, &mid).await;
    let a = players(&app, "dts_asof_a", 3).await;
    let b = players(&app, "dts_asof_b", 3).await;
    let ts1 = team_season(&app, &a).await;
    let ts2 = team_season(&app, &b).await;
    make_team_registration(&app, p1, ts1).await;
    make_team_registration(&app, p2, ts2).await;
    let map_time = Utc::now() - Duration::days(3);
    for (ts, ps) in [(ts1, &a), (ts2, &b)] {
        for p in ps {
            set_seat(&app, ts, *p, map_time - Duration::days(30), None).await;
        }
    }
    // a[0] left participant 1 yesterday and joined participant 2's roster.
    set_seat(
        &app,
        ts1,
        a[0],
        map_time - Duration::days(30),
        Some(Utc::now() - Duration::days(1)),
    )
    .await;
    sqlx::query("INSERT INTO league_team_members (team_season_id, player_id, role, status, joined_at) VALUES ($1, $2, 'player', 'active', $3)")
        .bind(ts2)
        .bind(a[0])
        .bind(Utc::now() - Duration::days(1))
        .execute(app.pool())
        .await
        .unwrap();

    let mut ps: Vec<(String, &str, Option<Uuid>)> = Vec::new();
    for (i, p) in a.iter().enumerate() {
        ps.push((format!("1{i}"), "CT", Some(*p)));
    }
    for (i, p) in b.iter().enumerate() {
        ps.push((format!("2{i}"), "T", Some(*p)));
    }
    let d = demo(&app, "dts_asof.dem", map_time, ("T", 13), ("CT", 3), &ps).await;
    link(&state, d, &mid, Some(1)).await;

    let rows = demo_rows(&app, &mid).await;
    let moved = rows.iter().find(|r| r.1 == a[0]).unwrap();
    assert_eq!(moved.0, p1, "he played for participant 1: {rows:?}");
    assert!(
        moved.4 && !moved.3,
        "rostered on participant 1 at the time: {rows:?}"
    );
}

/// PUG (ad-hoc) registrations have no team season: the ad-hoc members are
/// the evidence.
#[tokio::test]
async fn test_adhoc_teams_place_their_members() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (tid, mid, _, _) = create_tournament_with_matches(&app, "dts-adhoc").await;
    let (p1, p2) = sides(&app, &mid).await;
    let a = players(&app, "dts_adhoc_a", 2).await;
    let b = players(&app, "dts_adhoc_b", 2).await;
    for (reg, members) in [(p1, &a), (p2, &b)] {
        let team: Uuid = sqlx::query_scalar(
            "INSERT INTO tournament_adhoc_teams (tournament_id, name) VALUES ($1::uuid, 'pug') RETURNING id",
        )
        .bind(&tid)
        .fetch_one(app.pool())
        .await
        .unwrap();
        for m in members {
            sqlx::query("INSERT INTO tournament_adhoc_team_members (adhoc_team_id, player_id) VALUES ($1, $2)")
                .bind(team)
                .bind(m)
                .execute(app.pool())
                .await
                .unwrap();
        }
        sqlx::query(
            "UPDATE tournament_registrations SET adhoc_team_id = $2, player_id = NULL WHERE id = $1",
        )
        .bind(reg)
        .bind(team)
        .execute(app.pool())
        .await
        .unwrap();
    }
    let (_, sub) = create_test_player(&app, "dts_adhoc_sub").await;
    let ps = vec![
        ("1".to_string(), "team_1", Some(b[0])),
        ("2".to_string(), "team_1", Some(b[1])),
        ("3".to_string(), "team_1", Some(sub)),
        ("4".to_string(), "team_2", Some(a[0])),
        ("5".to_string(), "team_2", Some(a[1])),
    ];
    let d = demo(
        &app,
        "dts_adhoc.dem",
        Utc::now(),
        ("team_1", 13),
        ("team_2", 5),
        &ps,
    )
    .await;
    link(&state, d, &mid, Some(1)).await;

    let rows = demo_rows(&app, &mid).await;
    assert_eq!(rows.len(), 5, "{rows:?}");
    let row = |p: Uuid| rows.iter().find(|r| r.1 == p).copied().unwrap();
    assert_eq!(row(sub).0, p2, "the extra player goes with his team");
    assert!(row(sub).3, "and is a substitute");
    assert!(
        row(a[0]).4 && row(a[0]).0 == p1,
        "ad-hoc members are rostered"
    );
}

/// No safe mapping: nobody is placed by label. Players whose own evidence
/// names one side are placed; an unrostered player is left out.
#[tokio::test]
async fn test_unresolved_demo_places_only_players_with_own_evidence() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (_tid, mid, _, _) = create_tournament_with_matches(&app, "dts-unresolved").await;
    let (p1, p2) = sides(&app, &mid).await;
    let a = players(&app, "dts_unres_a", 2).await;
    let b = players(&app, "dts_unres_b", 2).await;
    let ts1 = team_season(&app, &a).await;
    let ts2 = team_season(&app, &b).await;
    make_team_registration(&app, p1, ts1).await;
    make_team_registration(&app, p2, ts2).await;
    let (_, stranger) = create_test_player(&app, "dts_unres_stranger").await;
    // Each label holds one player of each side: no clear side for either.
    let ps = vec![
        ("1".to_string(), "team_1", Some(a[0])),
        ("2".to_string(), "team_1", Some(b[0])),
        ("3".to_string(), "team_1", Some(stranger)),
        ("4".to_string(), "team_2", Some(a[1])),
        ("5".to_string(), "team_2", Some(b[1])),
    ];
    let d = demo(
        &app,
        "dts_unres.dem",
        Utc::now(),
        ("team_1", 13),
        ("team_2", 5),
        &ps,
    )
    .await;
    link(&state, d, &mid, Some(1)).await;

    let rows = demo_rows(&app, &mid).await;
    assert_eq!(rows.len(), 4, "the stranger is left out: {rows:?}");
    for (p, reg) in [(a[0], p1), (a[1], p1), (b[0], p2), (b[1], p2)] {
        assert_eq!(rows.iter().find(|r| r.1 == p).unwrap().0, reg);
    }
}

fn validator(state: &AppState) -> portal_api::adapters::DemoValidatorAdapter {
    let pool = state.db_pool.clone();
    portal_api::adapters::DemoValidatorAdapter::new(
        state.demo_service.clone(),
        state.result_service.clone(),
        Arc::new(portal_db::PgMatchLineupRepository::new(pool.clone())),
        Arc::new(portal_db::PgTournamentMatchRepository::new(pool.clone())),
        Arc::new(portal_db::PgTournamentRepository::new(pool.clone())),
        Arc::new(portal_db::PgTournamentRegistrationRepository::new(
            pool.clone(),
        )),
        Arc::new(portal_db::PgLeagueTeamMemberRepository::new(pool.clone())),
        Arc::new(portal_db::PgDemoSideEvidenceRepository::new(pool)),
        Arc::clone(&state.server_reservation_repo),
        state.eligibility_service.clone(),
    )
}

/// A server-sourced claim of `(p1, p2)` citing the match's demo links.
async fn claim(app: &TestApp, match_id: &str, winner: Uuid, score: (i32, i32)) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO result_claims (match_id, source, claimed_winner_registration_id, \
             claimed_participant1_score, claimed_participant2_score, demo_link_ids) \
         SELECT $1::uuid, 'server', $2, $3, $4, \
                ARRAY(SELECT id FROM demo_match_links WHERE match_id = $1::uuid) \
         RETURNING id",
    )
    .bind(match_id)
    .bind(winner)
    .bind(score.0)
    .bind(score.1)
    .fetch_one(app.pool())
    .await
    .unwrap()
}

/// The validator: a ringer's side follows his demo team (resolved through
/// the config), and the score is checked as participant 1 - participant 2,
/// so a claim with the winner reversed is a mismatch.
#[tokio::test]
async fn test_validator_sides_ringers_and_orients_the_score_by_evidence() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (tid, mid, _, _) = create_tournament_with_matches(&app, "dts-validator").await;
    let (p1, p2) = sides(&app, &mid).await;
    let s1 = steams("11", 2);
    let s2 = steams("12", 2);
    played_reservation(&app, &state, &tid, &mid, config(p1, &s1, p2, &s2)).await;
    // The demo lists participant 2's group first; it won 13-7.
    let ps = vec![
        (s2[0].clone(), "team_1", None),
        (s2[1].clone(), "team_1", None),
        ("ringer".to_string(), "team_1", None),
        (s1[0].clone(), "team_2", None),
        (s1[1].clone(), "team_2", None),
    ];
    let d = demo(
        &app,
        "dts_val.dem",
        Utc::now(),
        ("team_1", 13),
        ("team_2", 7),
        &ps,
    )
    .await;
    link(&state, d, &mid, Some(1)).await;
    let v = validator(&state);

    let right = claim(&app, &mid, p2, (7, 13)).await;
    let outcomes = v
        .validate_match_demos(mid.parse().unwrap(), right.into())
        .await
        .unwrap();
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    let o = &outcomes[0];
    assert!(
        o.validation.is_valid && o.validation.errors.is_empty(),
        "{o:?}"
    );
    let ringer = o
        .unrecognized_players
        .iter()
        .find(|u| u.steam_id == "ringer")
        .unwrap();
    assert_eq!(
        (ringer.team_side, ringer.registration_side),
        (TeamSide::Team2, 2)
    );
    // Config-listed players are unrecognised too (no accounts), each on
    // their own side.
    let listed = o
        .unrecognized_players
        .iter()
        .find(|u| u.steam_id == s1[0])
        .unwrap();
    assert_eq!(listed.registration_side, 1);

    sqlx::query("UPDATE result_claims SET status = 'superseded' WHERE id = $1")
        .bind(right)
        .execute(app.pool())
        .await
        .unwrap();
    let reversed = claim(&app, &mid, p1, (13, 7)).await;
    let outcomes = v
        .validate_match_demos(mid.parse().unwrap(), reversed.into())
        .await
        .unwrap();
    assert!(
        outcomes[0]
            .validation
            .errors
            .iter()
            .any(|e| e.contains("Score mismatch")),
        "a reversed winner is caught: {outcomes:?}"
    );
}

/// Without evidence the validator says the ringer's side is unknown rather
/// than putting him on team 1, and keeps the either-order score check.
#[tokio::test]
async fn test_validator_reports_an_unknown_side_when_unresolved() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (_tid, mid, _, _) = create_tournament_with_matches(&app, "dts-validator-unknown").await;
    let (p1, _p2) = sides(&app, &mid).await;
    let ps = vec![
        ("1".to_string(), "team_1", None),
        ("2".to_string(), "team_2", None),
    ];
    let d = demo(
        &app,
        "dts_val_unknown.dem",
        Utc::now(),
        ("team_1", 13),
        ("team_2", 7),
        &ps,
    )
    .await;
    link(&state, d, &mid, Some(1)).await;
    let c = claim(&app, &mid, p1, (7, 13)).await;
    let outcomes = validator(&state)
        .validate_match_demos(mid.parse().unwrap(), c.into())
        .await
        .unwrap();
    let o = &outcomes[0];
    assert!(o.validation.is_valid, "either order is accepted: {o:?}");
    assert_eq!(o.unrecognized_players.len(), 2);
    for u in &o.unrecognized_players {
        assert_eq!(
            (u.team_side, u.registration_side),
            (TeamSide::Unknown, 0),
            "{u:?}"
        );
    }
}

/// The validator never fails the completion saga over missing side
/// evidence: an evidence query error degrades to "sides unknown".
#[tokio::test]
async fn test_validator_survives_an_evidence_failure() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (tid, mid, _, _) = create_tournament_with_matches(&app, "dts-validator-broken").await;
    let (p1, p2) = sides(&app, &mid).await;
    let s1 = steams("21", 2);
    let s2 = steams("22", 2);
    played_reservation(&app, &state, &tid, &mid, config(p1, &s1, p2, &s2)).await;
    let ps = vec![
        (s2[0].clone(), "team_1", None),
        (s2[1].clone(), "team_1", None),
        (s1[0].clone(), "team_2", None),
        (s1[1].clone(), "team_2", None),
    ];
    let d = demo(
        &app,
        "dts_val_broken.dem",
        Utc::now(),
        ("team_1", 13),
        ("team_2", 7),
        &ps,
    )
    .await;
    link(&state, d, &mid, Some(1)).await;
    // Break one of the evidence queries.
    sqlx::query("ALTER TABLE league_team_members RENAME TO league_team_members_gone")
        .execute(app.pool())
        .await
        .unwrap();
    let c = claim(&app, &mid, p1, (13, 7)).await;
    let outcomes = validator(&state)
        .validate_match_demos(mid.parse().unwrap(), c.into())
        .await
        .expect("an evidence failure must not fail validation");
    let o = &outcomes[0];
    assert!(o.validation.is_valid, "either-order score check: {o:?}");
    assert!(
        o.unrecognized_players
            .iter()
            .all(|u| u.team_side == TeamSide::Unknown),
        "{o:?}"
    );
}

/// Save a demo's stats the way the pipeline does, auto-linking it.
async fn ingest(
    state: &AppState,
    app: &TestApp,
    file: &str,
    map: &str,
    at: DateTime<Utc>,
    players: &[(String, &str)],
) -> Uuid {
    let game_id = get_game_id(app.pool(), "cs2").await;
    let demo = DemoBuilder::new()
        .game_id(game_id)
        .file_name(file)
        .build_persisted(app.pool())
        .await;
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
    let summaries: serde_json::Map<String, Value> = players
        .iter()
        .map(|(s, _)| (s.clone(), json!({})))
        .collect();
    state
        .demo_service
        .save_demo_stats(
            portal_core::DemoId::from(demo.id),
            portal_domain::entities::ParsedDemoMetadata {
                map_name: map.to_string(),
                match_date: Some(at),
                team1_name: "team_1".to_string(),
                team2_name: "team_2".to_string(),
                team1_score: 13,
                team2_score: 4,
                total_rounds: 17,
                duration_seconds: None,
            },
            json!({ "match_date": at.to_rfc3339(), "player_summaries": summaries }),
            players
                .iter()
                .map(|(steam, label)| portal_domain::services::DemoPlayerInput {
                    steam_id: steam.clone(),
                    player_name: format!("p{steam}"),
                    team_name: Some((*label).to_string()),
                    stats: stats.clone(),
                })
                .collect(),
            true,
        )
        .await
        .expect("save stats");
    demo.id
}

/// A team match whose two rosters of six have Steam IDs, scheduled at `at`.
/// Returns (match, p1, p2, p1 roster, p2 roster) with rosters as
/// `(player, steam)`.
#[allow(clippy::type_complexity)]
async fn scheduled_team_match(
    app: &TestApp,
    slug: &str,
    at: DateTime<Utc>,
) -> (String, Uuid, Uuid, Vec<(Uuid, String)>, Vec<(Uuid, String)>) {
    let (tid, mid, _, _) = create_tournament_with_matches(app, slug).await;
    let (p1, p2) = sides(app, &mid).await;
    let mut rosters = Vec::new();
    for (side, reg) in [(1, p1), (2, p2)] {
        let members = players(app, &format!("{slug}_{side}"), 6).await;
        let ts = team_season(app, &members).await;
        make_team_registration(app, reg, ts).await;
        let mut roster = Vec::new();
        for (i, m) in members.iter().enumerate() {
            let steam = 76_561_198_100_000_000_i64 + i64::from(side) * 100 + i as i64;
            sqlx::query("UPDATE players SET steam_id_64 = $2 WHERE id = $1")
                .bind(m)
                .bind(steam)
                .execute(app.pool())
                .await
                .unwrap();
            set_seat(app, ts, *m, at - Duration::days(30), None).await;
            roster.push((*m, steam.to_string()));
        }
        rosters.push(roster);
    }
    app.post_json(
        &format!("/v1/admin/tournaments/{tid}/matches/{mid}/schedule"),
        &json!({ "scheduled_at": at.to_rfc3339() }),
    )
    .await
    .assert_status(axum::http::StatusCode::OK);
    let r2 = rosters.pop().unwrap();
    let r1 = rosters.pop().unwrap();
    (mid, p1, p2, r1, r2)
}

/// Map k's players: two of each roster, a different pair per map.
fn map_players(
    r1: &[(Uuid, String)],
    r2: &[(Uuid, String)],
    k: usize,
) -> Vec<(String, &'static str)> {
    let mut out = Vec::new();
    for i in [2 * k, 2 * k + 1] {
        out.push((r1[i].1.clone(), "team_2"));
        out.push((r2[i].1.clone(), "team_1"));
    }
    out
}

async fn link_numbers(app: &TestApp, match_id: &str) -> Vec<Option<i32>> {
    sqlx::query_scalar(
        "SELECT game_number FROM demo_match_links WHERE match_id = $1::uuid ORDER BY game_number",
    )
    .bind(match_id)
    .fetch_all(app.pool())
    .await
    .unwrap()
}

/// Three demos of one match auto-linked with no map number: each map's
/// lineup is added to, never replaced by the next, and a rebuild keeps all
/// of them.
#[tokio::test]
async fn test_unnumbered_auto_links_do_not_erase_each_other() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let at = Utc::now() + Duration::hours(1);
    let (mid, p1, p2, r1, r2) = scheduled_team_match(&app, "dts-unnum", at).await;
    for k in 0..3 {
        ingest(
            &state,
            &app,
            &format!("dts_unnum_{k}.dem"),
            "de_dust2",
            at + Duration::minutes(50 * k as i64),
            &map_players(&r1, &r2, k),
        )
        .await;
    }
    assert_eq!(link_numbers(&app, &mid).await, vec![None, None, None]);

    let check = |rows: Vec<(Uuid, Uuid, Option<i32>, bool, bool)>| {
        assert_eq!(rows.len(), 12, "every player of every map: {rows:?}");
        for (p, _) in &r1 {
            assert!(
                rows.iter().any(|r| r.1 == *p && r.0 == p1),
                "{p} on p1: {rows:?}"
            );
        }
        for (p, _) in &r2 {
            assert!(
                rows.iter().any(|r| r.1 == *p && r.0 == p2),
                "{p} on p2: {rows:?}"
            );
        }
    };
    check(demo_rows(&app, &mid).await);
    state
        .demo_service
        .rebuild_match_lineups(mid.parse().unwrap())
        .await
        .expect("rebuild");
    check(demo_rows(&app, &mid).await);
}

/// When the series' maps are known, an auto-linked demo takes the map
/// number of the one game on its map.
#[tokio::test]
async fn test_auto_link_takes_the_map_number_from_the_series() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let at = Utc::now() + Duration::hours(1);
    let (mid, _p1, _p2, r1, r2) = scheduled_team_match(&app, "dts-num", at).await;
    for (n, map) in [(1, "de_dust2"), (2, "de_ancient"), (3, "de_nuke")] {
        sqlx::query(
            "INSERT INTO tournament_match_games (match_id, game_number, map_id) VALUES ($1::uuid, $2, $3)",
        )
        .bind(&mid)
        .bind(n)
        .bind(map)
        .execute(app.pool())
        .await
        .unwrap();
    }
    // Ingested out of order, with the map name cased differently.
    for (k, map) in [(2, "DE_NUKE"), (0, "de_dust2"), (1, "de_ancient")] {
        ingest(
            &state,
            &app,
            &format!("dts_num_{k}.dem"),
            map,
            at + Duration::minutes(50 * k as i64),
            &map_players(&r1, &r2, k),
        )
        .await;
    }
    assert_eq!(
        link_numbers(&app, &mid).await,
        vec![Some(1), Some(2), Some(3)]
    );
    let rows = demo_rows(&app, &mid).await;
    assert_eq!(rows.len(), 12, "{rows:?}");
    for game in 1..=3 {
        assert_eq!(
            rows.iter().filter(|r| r.2 == Some(game)).count(),
            4,
            "{rows:?}"
        );
    }
}

async fn admin_link(
    app: &TestApp,
    demo: Uuid,
    match_id: &str,
    game: Option<i32>,
) -> axum::http::StatusCode {
    app.post_json(
        &format!("/v1/admin/demos/{demo}/link"),
        &json!({ "match_id": match_id, "game_number": game }),
    )
    .await
    .status
}

/// Two demos of one participant-indexed map with config evidence: the
/// partial first attempt (7-3) and the full replay (13-5), different
/// players in each. Returns (match, p1, p2, partial, full, p1 accounts,
/// p2 accounts).
#[allow(clippy::type_complexity)]
async fn two_demos_of_map_one(
    app: &TestApp,
    state: &AppState,
    slug: &str,
) -> (String, Uuid, Uuid, Uuid, Uuid, Vec<Uuid>, Vec<Uuid>) {
    let (tid, mid, _, _) = create_tournament_with_matches(app, slug).await;
    let (p1, p2) = sides(app, &mid).await;
    let s1 = steams(&format!("{}1", slug.len() % 10), 3);
    let s2 = steams(&format!("{}2", slug.len() % 10), 3);
    played_reservation(app, state, &tid, &mid, config(p1, &s1, p2, &s2)).await;
    let a = players(app, &format!("{slug}_a"), 3).await;
    let b = players(app, &format!("{slug}_b"), 3).await;
    let pick = |idx: [usize; 2]| -> Vec<(String, &'static str, Option<Uuid>)> {
        let mut out = Vec::new();
        for i in idx {
            out.push((s1[i].clone(), "team_1", Some(a[i])));
            out.push((s2[i].clone(), "team_2", Some(b[i])));
        }
        out
    };
    let partial = demo(
        app,
        &format!("{slug}_partial.dem"),
        Utc::now() - Duration::hours(2),
        ("team_1", 7),
        ("team_2", 3),
        &pick([0, 1]),
    )
    .await;
    let full = demo(
        app,
        &format!("{slug}_full.dem"),
        Utc::now() - Duration::hours(1),
        ("team_1", 13),
        ("team_2", 5),
        &pick([0, 2]),
    )
    .await;
    link(state, partial, &mid, Some(1)).await;
    link(state, full, &mid, Some(1)).await;
    (mid, p1, p2, partial, full, a, b)
}

/// A map can have several demos (an aborted attempt and the replay): both
/// link as map 1, the map's lineup is the union of their players, a
/// rebuild keeps it, and unlinking one leaves the other's players.
#[tokio::test]
async fn test_several_demos_of_one_map_union_their_players() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (mid, p1, p2, partial, _full, a, b) =
        two_demos_of_map_one(&app, &state, "dts-two-demos").await;
    assert_eq!(link_numbers(&app, &mid).await, vec![Some(1), Some(1)]);

    let check = |rows: &[(Uuid, Uuid, Option<i32>, bool, bool)], who: &[usize]| {
        assert_eq!(rows.len(), who.len() * 2, "{rows:?}");
        for &i in who {
            assert!(
                rows.iter()
                    .any(|r| r.1 == a[i] && r.0 == p1 && r.2 == Some(1)),
                "{rows:?}"
            );
            assert!(
                rows.iter()
                    .any(|r| r.1 == b[i] && r.0 == p2 && r.2 == Some(1)),
                "{rows:?}"
            );
        }
    };
    check(&demo_rows(&app, &mid).await, &[0, 1, 2]);
    state
        .demo_service
        .rebuild_match_lineups(mid.parse().unwrap())
        .await
        .expect("rebuild");
    check(&demo_rows(&app, &mid).await, &[0, 1, 2]);

    state
        .demo_service
        .unlink_from_match(portal_core::DemoId::from(partial), mid.parse().unwrap())
        .await
        .expect("unlink");
    check(&demo_rows(&app, &mid).await, &[0, 2]);
}

/// With two demos of a map in the claim, the validator checks the completed
/// one (the series reconciler's rule): the partial 7-3 attempt is not
/// reported as a score mismatch against the 13-5 result.
#[tokio::test]
async fn test_validator_checks_the_completed_demo_of_a_map() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (mid, p1, _p2, _partial, _full, _a, _b) =
        two_demos_of_map_one(&app, &state, "dts-val-two").await;
    let c = claim(&app, &mid, p1, (13, 5)).await;
    let outcomes = validator(&state)
        .validate_match_demos(mid.parse().unwrap(), c.into())
        .await
        .unwrap();
    // Every player has an account and the completed demo agrees with the
    // claim, so nothing is reported; checking the partial demo too would
    // have reported a 7-3 score mismatch.
    assert!(outcomes.is_empty(), "{outcomes:?}");
}

/// An unnumbered link can be given its map number by an admin re-link: the
/// demo's lineup moves from the unnumbered rows to that map. A second demo
/// can join the same map (its players are added); the same number again is
/// a conflict.
#[tokio::test]
async fn test_admin_relink_numbers_an_unnumbered_link() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let at = Utc::now() + Duration::hours(1);
    let (mid, p1, p2, r1, r2) = scheduled_team_match(&app, "dts-renumber", at).await;
    let dev = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
    assign_role_to_user(app.pool(), dev, "platform_admin").await;
    let mut demos = Vec::new();
    for k in 0..2 {
        demos.push(
            ingest(
                &state,
                &app,
                &format!("dts_renum_{k}.dem"),
                "de_dust2",
                at + Duration::minutes(50 * k as i64),
                &map_players(&r1, &r2, k),
            )
            .await,
        );
    }
    assert_eq!(link_numbers(&app, &mid).await, vec![None, None]);
    assert_eq!(demo_rows(&app, &mid).await.len(), 8);

    assert_eq!(
        admin_link(&app, demos[0], &mid, Some(1)).await,
        axum::http::StatusCode::OK
    );
    let rows = demo_rows(&app, &mid).await;
    assert_eq!(rows.len(), 8, "{rows:?}");
    let map1: Vec<_> = rows.iter().filter(|r| r.2 == Some(1)).collect();
    assert_eq!(map1.len(), 4, "demo 0's players moved to map 1: {rows:?}");
    for i in 0..2 {
        assert!(map1.iter().any(|r| r.1 == r1[i].0 && r.0 == p1));
        assert!(map1.iter().any(|r| r.1 == r2[i].0 && r.0 == p2));
    }
    let unnumbered: Vec<_> = rows.iter().filter(|r| r.2.is_none()).collect();
    assert_eq!(
        unnumbered.len(),
        4,
        "only demo 1's players stay unnumbered: {rows:?}"
    );
    assert!(unnumbered.iter().all(|r| r.1 != r1[0].0 && r.1 != r1[1].0));

    // Another demo may join map 1; re-linking to the number a link
    // already has is a conflict.
    assert_eq!(
        admin_link(&app, demos[0], &mid, Some(1)).await,
        axum::http::StatusCode::CONFLICT
    );
    assert_eq!(
        admin_link(&app, demos[1], &mid, Some(1)).await,
        axum::http::StatusCode::OK
    );
    let rows = demo_rows(&app, &mid).await;
    assert!(
        rows.iter().all(|r| r.2 == Some(1)),
        "both demos' players are map 1's, none unnumbered: {rows:?}"
    );
    assert_eq!(rows.len(), 8);
}

/// `went_live_at` is when the series went live: a later map's `going_live`
/// does not restamp it.
#[tokio::test]
async fn test_went_live_at_keeps_the_first_map() {
    use portal_domain::repositories::ServerReservationRepository;
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (tid, mid, _, _) = create_tournament_with_matches(&app, "dts-went-live").await;
    let game_id = get_game_id_str(&app).await;
    seed_available_server(&state, &game_id, "Live box").await;
    let (reservation, _) = seed_allocated_reservation(&state, &mid, &tid, &game_id).await;
    let first = Utc::now() - Duration::hours(1);
    state
        .server_reservation_repo
        .mark_live(reservation.id, first)
        .await
        .unwrap();
    state
        .server_reservation_repo
        .mark_live(reservation.id, Utc::now())
        .await
        .unwrap();
    let stored = state
        .server_reservation_repo
        .find_by_id(reservation.id)
        .await
        .unwrap()
        .unwrap();
    let went_live = stored.went_live_at.unwrap();
    assert!(
        (went_live - first).num_milliseconds().abs() < 5,
        "{went_live} vs {first}"
    );
}

// =============================================================================
// Player records: profile W/L derived from the per-match ledger
// =============================================================================

/// `(steam, label, account)` demo players: `r1[i]` on `team_1`, `r2[i]` on
/// `team_2`.
fn team_players(
    r1: &[(Uuid, String)],
    r2: &[(Uuid, String)],
    idx: &[usize],
) -> Vec<(String, &'static str, Option<Uuid>)> {
    let mut out = Vec::new();
    for &i in idx {
        out.push((r1[i].1.clone(), "team_1", Some(r1[i].0)));
        out.push((r2[i].1.clone(), "team_2", Some(r2[i].0)));
    }
    out
}

/// A player's ledger row for the match: (outcome, registration).
async fn ledger_row(
    app: &TestApp,
    match_id: &str,
    player: Uuid,
) -> Option<(Option<String>, Option<Uuid>)> {
    sqlx::query_as(
        "SELECT outcome, registration_id FROM player_match_stats_applied \
         WHERE match_id = $1::uuid AND player_id = $2 AND voided_at IS NULL",
    )
    .bind(match_id)
    .bind(player)
    .fetch_optional(app.pool())
    .await
    .unwrap()
}

/// A player's CS2 record: (played, wins, losses, win streak, best streak).
async fn record_of(app: &TestApp, player: Uuid) -> (i32, i32, i32, i32, i32) {
    let game_id = get_game_id(app.pool(), "cs2").await;
    sqlx::query_as(
        "SELECT matches_played, wins, losses, win_streak, best_win_streak \
         FROM player_game_profiles WHERE player_id = $1 AND game_id = $2",
    )
    .bind(player)
    .bind(game_id)
    .fetch_optional(app.pool())
    .await
    .unwrap()
    .unwrap_or_default()
}

/// Record the match as won by `winner` (2-0 or 0-2) at `at`, then run what
/// the completion's stats step runs: the match's record reconciliation.
async fn complete_and_credit(
    app: &TestApp,
    state: &AppState,
    match_id: &str,
    winner: Uuid,
    at: DateTime<Utc>,
) -> portal_domain::entities::player_match_record::MatchRecordsReconciliation {
    sqlx::query(
        "UPDATE tournament_matches SET status = 'completed', completed_at = $3, \
           winner_registration_id = $2, \
           loser_registration_id = CASE WHEN participant1_registration_id = $2 \
             THEN participant2_registration_id ELSE participant1_registration_id END, \
           participant1_score = CASE WHEN participant1_registration_id = $2 THEN 2 ELSE 0 END, \
           participant2_score = CASE WHEN participant1_registration_id = $2 THEN 0 ELSE 2 END \
         WHERE id = $1::uuid",
    )
    .bind(match_id)
    .bind(winner)
    .bind(at)
    .execute(app.pool())
    .await
    .unwrap();
    state
        .match_record_service
        .reconcile_match(match_id.parse().unwrap(), false)
        .await
        .expect("reconcile")
}

/// JD Vance and Louj.: map 2's demo was parsed after the match completed,
/// so its players were never credited. Now the lineup built after
/// completion reconciles the match: they are credited with the result, and
/// reconciling again changes nothing.
#[tokio::test]
async fn test_a_lineup_built_after_completion_is_credited() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let at = Utc::now() + Duration::hours(1);
    let (mid, p1, p2, r1, r2) = scheduled_team_match(&app, "dts-rec-late", at).await;
    let map1 = demo(
        &app,
        "dts_rec_late_1.dem",
        at,
        ("team_1", 13),
        ("team_2", 4),
        &team_players(&r1, &r2, &[0, 1]),
    )
    .await;
    link(&state, map1, &mid, Some(1)).await;
    complete_and_credit(&app, &state, &mid, p1, at + Duration::hours(2)).await;
    assert_eq!(
        ledger_row(&app, &mid, r1[0].0).await,
        Some((Some("win".into()), Some(p1)))
    );
    assert_eq!(
        ledger_row(&app, &mid, r2[0].0).await,
        Some((Some("loss".into()), Some(p2)))
    );
    assert_eq!(ledger_row(&app, &mid, r1[2].0).await, None);

    // Map 2's demo lands after completion with two more players a side.
    let map2 = demo(
        &app,
        "dts_rec_late_2.dem",
        at + Duration::minutes(50),
        ("team_1", 13),
        ("team_2", 9),
        &team_players(&r1, &r2, &[2, 3]),
    )
    .await;
    link(&state, map2, &mid, Some(2)).await;
    for i in [2, 3] {
        assert_eq!(
            ledger_row(&app, &mid, r1[i].0).await,
            Some((Some("win".into()), Some(p1)))
        );
        assert_eq!(record_of(&app, r1[i].0).await, (1, 1, 0, 1, 1));
        assert_eq!(
            ledger_row(&app, &mid, r2[i].0).await,
            Some((Some("loss".into()), Some(p2)))
        );
        assert_eq!(record_of(&app, r2[i].0).await, (1, 0, 1, 0, 0));
    }
    // The map-1 players are unchanged, and counted once.
    assert_eq!(record_of(&app, r1[0].0).await, (1, 1, 0, 1, 1));

    // Re-running is a no-op.
    let again = state
        .match_record_service
        .reconcile_match(mid.parse().unwrap(), false)
        .await
        .unwrap();
    assert_eq!((again.added, again.changed, again.removed), (0, 0, 0));
    assert_eq!(again.records.len(), 8);
    assert!(again.players.iter().all(|p| !p.changed()), "{again:?}");
}

/// Kongu: the old lineup had him on the winning side; the rebuilt lineup
/// puts him with the team he played for, which lost. His outcome flips and
/// his record is recomputed: no win left behind.
#[tokio::test]
async fn test_a_player_moved_side_has_the_outcome_flipped() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let at = Utc::now() + Duration::hours(1);
    let (mid, p1, p2, r1, r2) = scheduled_team_match(&app, "dts-rec-moved", at).await;
    let kongu = r2[0].0;
    // The stale label-order lineup: Kongu among participant 1's players.
    for (reg, player) in [(p1, r1[0].0), (p1, r1[1].0), (p1, kongu), (p2, r2[1].0)] {
        sqlx::query(
            "INSERT INTO match_lineups (match_id, registration_id, status, locked_at) \
             VALUES ($1::uuid, $2, 'locked', NOW()) ON CONFLICT DO NOTHING",
        )
        .bind(&mid)
        .bind(reg)
        .execute(app.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO match_lineup_players (lineup_id, player_id, source, game_number, is_substitute, was_rostered) \
             SELECT id, $3, 'demo', 1, false, true FROM match_lineups \
             WHERE match_id = $1::uuid AND registration_id = $2",
        )
        .bind(&mid)
        .bind(reg)
        .bind(player)
        .execute(app.pool())
        .await
        .unwrap();
    }
    complete_and_credit(&app, &state, &mid, p1, at + Duration::hours(2)).await;
    assert_eq!(
        ledger_row(&app, &mid, kongu).await,
        Some((Some("win".into()), Some(p1)))
    );
    assert_eq!(record_of(&app, kongu).await, (1, 1, 0, 1, 1));

    // The demo, linked, rebuilds map 1: Kongu played with participant 2.
    let map1 = demo(
        &app,
        "dts_rec_moved_1.dem",
        at,
        ("team_1", 13),
        ("team_2", 4),
        &team_players(&r1, &r2, &[0, 1]),
    )
    .await;
    link(&state, map1, &mid, Some(1)).await;
    assert_eq!(
        ledger_row(&app, &mid, kongu).await,
        Some((Some("loss".into()), Some(p2)))
    );
    assert_eq!(record_of(&app, kongu).await, (1, 0, 1, 0, 0));
}

/// An admin override that reverses the winner flips every credited
/// player's outcome and record.
#[tokio::test]
async fn test_a_result_override_flips_every_outcome() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let at = Utc::now() + Duration::hours(1);
    let (mid, p1, p2, r1, r2) = scheduled_team_match(&app, "dts-rec-override", at).await;
    let map1 = demo(
        &app,
        "dts_rec_override_1.dem",
        at,
        ("team_1", 13),
        ("team_2", 4),
        &team_players(&r1, &r2, &[0, 1]),
    )
    .await;
    link(&state, map1, &mid, Some(1)).await;
    complete_and_credit(&app, &state, &mid, p1, at + Duration::hours(2)).await;
    assert_eq!(record_of(&app, r1[0].0).await, (1, 1, 0, 1, 1));

    let tid: Uuid =
        sqlx::query_scalar("SELECT tournament_id FROM tournament_matches WHERE id = $1::uuid")
            .bind(&mid)
            .fetch_one(app.pool())
            .await
            .unwrap();
    app.post_json(
        &format!("/v1/admin/tournaments/{tid}/matches/{mid}/result-override"),
        &json!({
            "participant1_score": 0,
            "participant2_score": 2,
            "reason": "The demo shows participant 2 won both maps.",
        }),
    )
    .await
    .assert_status(axum::http::StatusCode::OK);

    for i in [0, 1] {
        assert_eq!(
            ledger_row(&app, &mid, r1[i].0).await,
            Some((Some("loss".into()), Some(p1)))
        );
        assert_eq!(record_of(&app, r1[i].0).await, (1, 0, 1, 0, 0));
        assert_eq!(
            ledger_row(&app, &mid, r2[i].0).await,
            Some((Some("win".into()), Some(p2)))
        );
        assert_eq!(record_of(&app, r2[i].0).await, (1, 1, 0, 1, 1));
    }
}

/// Streaks are recomputed in completion order, whatever order the matches
/// are reconciled in: a win completed first and a loss completed later is
/// no current streak, best 1.
#[tokio::test]
async fn test_streaks_follow_completion_order() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (_, early, _, _) = create_tournament_with_matches(&app, "dts-streak-early").await;
    let (_, late, _, _) = create_tournament_with_matches(&app, "dts-streak-late").await;
    // Both tournaments register the dev player and an opponent: find the
    // dev player's registration in each.
    let player_of = |reg: Uuid| {
        let pool = app.pool().clone();
        async move {
            sqlx::query_scalar::<_, Uuid>(
                "SELECT player_id FROM tournament_registrations WHERE id = $1",
            )
            .bind(reg)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let (e1, e2) = sides(&app, &early).await;
    let (l1, l2) = sides(&app, &late).await;
    let (pe1, pe2, pl1) = (
        player_of(e1).await,
        player_of(e2).await,
        player_of(l1).await,
    );
    let me = if pe1 == pl1 || pe1 == player_of(l2).await {
        pe1
    } else {
        pe2
    };
    let me_early = if pe1 == me { e1 } else { e2 };
    let other_late = if pl1 == me { l2 } else { l1 };

    let day = Utc::now() - Duration::days(3);
    // The later loss is reconciled first, the earlier win second.
    complete_and_credit(&app, &state, &late, other_late, day + Duration::days(1)).await;
    complete_and_credit(&app, &state, &early, me_early, day).await;
    assert_eq!(record_of(&app, me).await, (2, 1, 1, 0, 1));
    let first_last: (Option<DateTime<Utc>>, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT first_match_at, last_match_at FROM player_game_profiles \
         WHERE player_id = $1 AND game_id = $2",
    )
    .bind(me)
    .bind(get_game_id(app.pool(), "cs2").await)
    .fetch_one(app.pool())
    .await
    .unwrap();
    let close =
        |a: Option<DateTime<Utc>>, b: DateTime<Utc>| (a.unwrap() - b).num_milliseconds().abs() < 5;
    assert!(close(first_last.0, day) && close(first_last.1, day + Duration::days(1)));
}

/// Per-round scores as the parser writes them: numbered within the demo,
/// so every demo's rounds start at the first again (a backup restore's
/// demo too).
fn rounds_json(rounds: i32) -> Value {
    let rounds: Vec<Value> = (1..=rounds)
        .map(|n| json!({"round_number": n, "round_score": {"team_1": n, "team_2": 0}}))
        .collect();
    json!({ "rounds": rounds })
}

/// A map's lineup is the union of every demo's players with live rounds,
/// a first attempt's included, even though each demo numbers its rounds
/// from the start.
#[tokio::test]
async fn test_every_attempt_of_a_map_is_in_its_lineup() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (mid, p1, p2, partial, full, a, b) =
        two_demos_of_map_one(&app, &state, "dts-attempts").await;
    for (demo, rounds) in [(partial, 10), (full, 18)] {
        sqlx::query("UPDATE demos SET stats_json = $2 WHERE id = $1")
            .bind(demo)
            .bind(rounds_json(rounds))
            .execute(app.pool())
            .await
            .unwrap();
    }
    state
        .demo_service
        .rebuild_match_lineups(mid.parse().unwrap())
        .await
        .unwrap();
    let rows = demo_rows(&app, &mid).await;
    assert_eq!(rows.len(), 6, "{rows:?}");
    for i in 0..3 {
        assert!(rows.iter().any(|r| r.1 == a[i] && r.0 == p1), "{rows:?}");
        assert!(rows.iter().any(|r| r.1 == b[i] && r.0 == p2), "{rows:?}");
    }
}

/// With no completed demo of a map, the validator checks all of them: two
/// partial attempts against a 13-5 claim are reported.
#[tokio::test]
async fn test_validator_checks_every_demo_when_none_completed() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let (mid, p1, _p2, _partial, full, _a, _b) =
        two_demos_of_map_one(&app, &state, "dts-val-none").await;
    sqlx::query(
        "UPDATE demos SET metadata = metadata || '{\"team1_score\": 9, \"team2_score\": 5, \"total_rounds\": 14}'::jsonb \
         WHERE id = $1",
    )
    .bind(full)
    .execute(app.pool())
    .await
    .unwrap();
    let c = claim(&app, &mid, p1, (13, 5)).await;
    let outcomes = validator(&state)
        .validate_match_demos(mid.parse().unwrap(), c.into())
        .await
        .unwrap();
    assert!(
        !outcomes.is_empty(),
        "both partial demos are checked: {outcomes:?}"
    );
}

/// A dry-run rebuild reports the lineup slots and records that would change
/// and writes nothing.
#[tokio::test]
async fn test_a_dry_run_rebuild_writes_nothing() {
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let at = Utc::now() + Duration::hours(1);
    let (mid, p1, _p2, r1, r2) = scheduled_team_match(&app, "dts-dry", at).await;
    let map1 = demo(
        &app,
        "dts_dry_1.dem",
        at,
        ("team_1", 13),
        ("team_2", 4),
        &team_players(&r1, &r2, &[0, 1]),
    )
    .await;
    link(&state, map1, &mid, Some(1)).await;
    complete_and_credit(&app, &state, &mid, p1, at + Duration::hours(2)).await;
    // The lineup is lost (and the records with it).
    sqlx::query(
        "DELETE FROM match_lineup_players mlp USING match_lineups ml \
         WHERE ml.id = mlp.lineup_id AND ml.match_id = $1::uuid AND mlp.source = 'demo'",
    )
    .bind(&mid)
    .execute(app.pool())
    .await
    .unwrap();
    state
        .match_record_service
        .reconcile_match(mid.parse().unwrap(), false)
        .await
        .unwrap();
    let record_before = record_of(&app, r1[0].0).await;
    let ledger_before: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM player_match_stats_applied WHERE match_id = $1::uuid AND voided_at IS NULL",
    )
    .bind(&mid)
    .fetch_one(app.pool())
    .await
    .unwrap();

    let admin = create_test_player(&app, "dts_dry_admin").await;
    let audit = portal_domain::repositories::match_rescue::RescueAudit {
        admin_id: portal_core::UserId::from(admin.0),
        reason: "preview".into(),
    };
    let preview =
        portal_api::admin_rescue::rebuild_lineups(&state, mid.parse().unwrap(), &audit, true)
            .await
            .unwrap();
    assert!(preview.dry_run);
    assert_eq!(preview.lineup_changes.len(), 4, "{preview:?}");
    assert!(
        preview
            .record_changes
            .iter()
            .any(|c| c.player_id == r1[0].0.to_string() && c.after.wins == 1),
        "{preview:?}"
    );

    assert!(demo_rows(&app, &mid).await.is_empty());
    assert_eq!(record_of(&app, r1[0].0).await, record_before);
    let ledger_after: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM player_match_stats_applied WHERE match_id = $1::uuid AND voided_at IS NULL",
    )
    .bind(&mid)
    .fetch_one(app.pool())
    .await
    .unwrap();
    assert_eq!(ledger_after, ledger_before);
}

fn stats_updater(state: &AppState, app: &TestApp) -> portal_api::state::AppStatsUpdaterAdapter {
    let pool = app.pool().clone();
    portal_api::adapters::StatsUpdaterAdapter::new(
        Arc::new(portal_db::PgTournamentMatchRepository::new(pool.clone())),
        Arc::new(portal_db::PgTournamentRepository::new(pool.clone())),
        Arc::new(portal_db::PgDemoMatchLinkRepository::new(pool.clone())),
        portal_db::GameRepository::new(pool),
        state.match_record_service.clone(),
        Arc::clone(&state.plugin_manager),
    )
}

/// The player's CS2 `game_specific_stats` matches count.
async fn stats_matches(app: &TestApp, player: Uuid) -> Option<i64> {
    let game_id = get_game_id(app.pool(), "cs2").await;
    sqlx::query_scalar::<_, Option<i64>>(
        "SELECT (game_specific_stats->>'matches_played')::bigint FROM player_game_profiles \
         WHERE player_id = $1 AND game_id = $2",
    )
    .bind(player)
    .bind(game_id)
    .fetch_optional(app.pool())
    .await
    .unwrap()
    .flatten()
}

/// Completed with no demo yet: the credited players' game stats are left
/// owed (not marked applied with nothing applied), and the demo linked later
/// applies them, once.
#[tokio::test]
async fn test_game_stats_wait_for_the_demo() {
    use portal_domain::services::tournament::MatchStatsUpdater;
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let updater = stats_updater(&state, &app);
    let at = Utc::now() + Duration::hours(1);
    let (mid, p1, p2, r1, r2) = scheduled_team_match(&app, "dts-late-stats", at).await;
    let match_id: portal_core::TournamentMatchId = mid.parse().unwrap();
    // A declared lineup credits one player a side.
    for (reg, player) in [(p1, r1[0].0), (p2, r2[0].0)] {
        sqlx::query(
            "INSERT INTO match_lineups (match_id, registration_id, status, locked_at) \
             VALUES ($1::uuid, $2, 'locked', NOW()) ON CONFLICT DO NOTHING",
        )
        .bind(&mid)
        .bind(reg)
        .execute(app.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO match_lineup_players (lineup_id, player_id, source, is_substitute, was_rostered) \
             SELECT id, $3, 'declared', false, true FROM match_lineups \
             WHERE match_id = $1::uuid AND registration_id = $2",
        )
        .bind(&mid)
        .bind(reg)
        .bind(player)
        .execute(app.pool())
        .await
        .unwrap();
    }
    sqlx::query(
        "UPDATE tournament_matches SET status = 'completed', completed_at = $2, \
           winner_registration_id = $3, loser_registration_id = $4 WHERE id = $1::uuid",
    )
    .bind(&mid)
    .bind(at + Duration::hours(2))
    .bind(p1)
    .bind(p2)
    .execute(app.pool())
    .await
    .unwrap();
    updater
        .update_player_stats(match_id, p1.into(), p2.into(), false)
        .await
        .unwrap();
    assert_eq!(record_of(&app, r1[0].0).await, (1, 1, 0, 1, 1));
    assert_eq!(
        state
            .match_record_service
            .pending_game_stats(match_id)
            .await
            .unwrap()
            .len(),
        2
    );
    assert_eq!(stats_matches(&app, r1[0].0).await, None);

    // The demo is parsed and linked: its lineup write reconciles the match,
    // which applies the owed stats.
    let map1 = demo(
        &app,
        "dts_late_stats_1.dem",
        at,
        ("team_1", 13),
        ("team_2", 4),
        &team_players(&r1, &r2, &[0]),
    )
    .await;
    link(&state, map1, &mid, Some(1)).await;
    assert!(
        state
            .match_record_service
            .pending_game_stats(match_id)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(stats_matches(&app, r1[0].0).await, Some(1));
    assert_eq!(stats_matches(&app, r2[0].0).await, Some(1));

    // Reconciling again applies nothing more.
    MatchStatsUpdater::reconcile_match_records(&updater, match_id)
        .await
        .unwrap();
    assert_eq!(stats_matches(&app, r1[0].0).await, Some(1));
    assert_eq!(record_of(&app, r1[0].0).await, (1, 1, 0, 1, 1));
}

/// Complete, reset, replay, complete: the ledger rows are voided by the
/// reset and revived by the replay, so the match's game stats are applied
/// once. A completion whose stats step was skipped is caught up by the next
/// reconciliation.
#[tokio::test]
async fn test_a_replayed_match_applies_game_stats_once() {
    use portal_domain::services::tournament::MatchStatsUpdater;
    let app = TestApp::new().await;
    let state = state_for(&app).await;
    let updater = stats_updater(&state, &app);
    let at = Utc::now() + Duration::hours(1);
    let (mid, p1, p2, r1, r2) = scheduled_team_match(&app, "dts-replay", at).await;
    let map1 = demo(
        &app,
        "dts_replay_1.dem",
        at,
        ("team_1", 13),
        ("team_2", 4),
        &team_players(&r1, &r2, &[0, 1]),
    )
    .await;
    link(&state, map1, &mid, Some(1)).await;
    let match_id: portal_core::TournamentMatchId = mid.parse().unwrap();

    // Completed, but the stats step never ran: the rows are owed stats.
    complete_and_credit(&app, &state, &mid, p1, at + Duration::hours(2)).await;
    assert_eq!(
        state
            .match_record_service
            .pending_game_stats(match_id)
            .await
            .unwrap()
            .len(),
        4
    );
    // The next reconciliation applies them.
    MatchStatsUpdater::reconcile_match_records(&updater, match_id)
        .await
        .unwrap();
    assert!(
        state
            .match_record_service
            .pending_game_stats(match_id)
            .await
            .unwrap()
            .is_empty()
    );
    let stamp = |app: &TestApp, player: Uuid| {
        let pool = app.pool().clone();
        let mid = mid.clone();
        async move {
            sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
                "SELECT game_stats_applied_at FROM player_match_stats_applied \
                 WHERE match_id = $1::uuid AND player_id = $2",
            )
            .bind(mid)
            .bind(player)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let applied = stamp(&app, r1[0].0).await;
    assert!(applied.is_some());
    assert_eq!(record_of(&app, r1[0].0).await, (1, 1, 0, 1, 1));

    // Reset (as the admin reset from Disputed leaves it): the rows are
    // voided, not deleted, and stop counting.
    sqlx::query(
        "UPDATE tournament_matches SET status = 'in_progress', completed_at = NULL, \
           winner_registration_id = NULL, loser_registration_id = NULL WHERE id = $1::uuid",
    )
    .bind(&mid)
    .execute(app.pool())
    .await
    .unwrap();
    let reset = MatchStatsUpdater::reconcile_match_records(&updater, match_id).await;
    reset.unwrap();
    assert_eq!(ledger_row(&app, &mid, r1[0].0).await, None);
    assert_eq!(record_of(&app, r1[0].0).await, (0, 0, 0, 0, 0));
    assert_eq!(stamp(&app, r1[0].0).await, applied);

    // Replayed and completed the other way: the same rows are revived with
    // the new outcome, and the stats are not applied again.
    sqlx::query(
        "UPDATE tournament_matches SET status = 'completed', completed_at = $2, \
           winner_registration_id = $3, loser_registration_id = $4 WHERE id = $1::uuid",
    )
    .bind(&mid)
    .bind(at + Duration::hours(3))
    .bind(p2)
    .bind(p1)
    .execute(app.pool())
    .await
    .unwrap();
    updater
        .update_player_stats(match_id, p2.into(), p1.into(), false)
        .await
        .unwrap();
    assert_eq!(
        ledger_row(&app, &mid, r1[0].0).await,
        Some((Some("loss".into()), Some(p1)))
    );
    assert_eq!(record_of(&app, r1[0].0).await, (1, 0, 1, 0, 0));
    assert_eq!(stamp(&app, r1[0].0).await, applied);
    assert!(
        !state
            .match_record_service
            .apply_game_stats_once(
                r1[0].0.into(),
                get_game_id(app.pool(), "cs2").await.into(),
                match_id,
                &|_| Some(json!({}))
            )
            .await
            .unwrap()
    );
    let rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM player_match_stats_applied WHERE match_id = $1::uuid",
    )
    .bind(&mid)
    .fetch_one(app.pool())
    .await
    .unwrap();
    assert_eq!(rows, 4);
}
