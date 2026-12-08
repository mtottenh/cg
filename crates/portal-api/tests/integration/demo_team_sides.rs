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
