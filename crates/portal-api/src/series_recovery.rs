//! Recovering map results the game server's webhooks never delivered.
//!
//! MatchZy does not retry webhooks: a lost `map_result` leaves its game row
//! open even though the map was played. The map's demo is uploaded and
//! parsed independently, and its final score says who won — but the demo
//! names its teams generically (`team_1` / `team_2`, whichever side the
//! parser saw first), so a team label says nothing about which registration
//! it is. The side is decided from WHO played: every demo player that can be
//! matched to one registration's effective roster (account link or Steam
//! ID) votes for that side, and the mapping is used only when both labels
//! land on different registrations with no player contradicting it.
//! Anything else is left for an admin.

use crate::game_server_flow::effective_player_ids;
use crate::state::AppState;
use chrono::{Duration, Utc};
use portal_core::ids::{
    PlayerId, TournamentMatchGameId, TournamentMatchId, TournamentRegistrationId,
};
use portal_core::types::DemoStatus;
use portal_domain::entities::{DemoPlayer, TournamentMatch, TournamentMatchGame};
use portal_domain::repositories::{DemoMatchLinkWithData, TournamentMatchGameRepository};
use std::collections::{HashMap, HashSet};

/// How long a linked demo that is still being parsed is worth waiting for
/// before the reconciler gives up on it and hands the series to an admin.
const DEMO_PARSE_WAIT_MINUTES: i64 = 30;

/// What [`fill_lost_maps_from_demos`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DemoFill {
    /// Game rows whose result was filled from a demo.
    pub filled: usize,
    /// A demo linked to an unfinished map is still being parsed (recently
    /// uploaded): worth asking again on a later pass.
    pub waiting: bool,
}

/// One registration's players, by account and by Steam ID.
#[derive(Debug, Default)]
pub(crate) struct Roster {
    pub players: HashSet<PlayerId>,
    pub steam_ids: HashSet<String>,
}

impl Roster {
    fn contains(&self, player: &DemoPlayer) -> bool {
        player
            .player_id
            .is_some_and(|id| self.players.contains(&id))
            || self.steam_ids.contains(player.steam_id.trim())
    }
}

/// Which registration the demo's FIRST team label is: `Some(true)` for
/// participant 1, `Some(false)` for participant 2, `None` when the rosters
/// do not decide it unambiguously.
///
/// A demo player on both rosters (or neither) carries no information and is
/// ignored. Each label needs at least one player placed, all of its placed
/// players on the same registration, and the two labels on different ones.
pub(crate) fn demo_team1_is_participant1(
    demo_team1: &[&DemoPlayer],
    demo_team2: &[&DemoPlayer],
    roster1: &Roster,
    roster2: &Roster,
) -> Option<bool> {
    let votes = |team: &[&DemoPlayer]| {
        let (mut on1, mut on2) = (0usize, 0usize);
        for p in team {
            match (roster1.contains(p), roster2.contains(p)) {
                (true, false) => on1 += 1,
                (false, true) => on2 += 1,
                _ => {}
            }
        }
        (on1, on2)
    };
    let (t1_on1, t1_on2) = votes(demo_team1);
    let (t2_on1, t2_on2) = votes(demo_team2);
    if t1_on1 > 0 && t2_on2 > 0 && t1_on2 == 0 && t2_on1 == 0 {
        Some(true)
    } else if t1_on2 > 0 && t2_on1 > 0 && t1_on1 == 0 && t2_on2 == 0 {
        Some(false)
    } else {
        None
    }
}

async fn roster(
    state: &AppState,
    match_id: TournamentMatchId,
    registration_id: TournamentRegistrationId,
) -> Option<Roster> {
    let ids = effective_player_ids(state, match_id, registration_id)
        .await
        .ok()?;
    let mut roster = Roster::default();
    for id in ids {
        roster.players.insert(id);
        if let Ok(player) = state.player_service.get_player(id).await
            && let Some(steam) = player.steam_id.as_deref().map(str::trim)
            && !steam.is_empty()
        {
            roster.steam_ids.insert(steam.to_string());
        }
    }
    Some(roster)
}

fn same_map(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    !a.is_empty() && a.eq_ignore_ascii_case(b)
}

/// The round rules a map was played under, to tell a finished map from one
/// that stopped part-way (an admin ending the match mid-map, a restarted
/// map whose first attempt left a partial demo).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MapWinRules {
    /// `mp_maxrounds`: regulation length (24 = MR12).
    pub max_rounds: i32,
    /// `mp_overtime_enable`.
    pub overtime: bool,
    /// `mp_overtime_maxrounds`: length of one overtime (6 = MR3).
    pub overtime_max_rounds: i32,
}

impl Default for MapWinRules {
    /// CS2 / MatchZy competitive defaults: MR12, MR3 overtime.
    ///
    /// Assumes the server runs MatchZy's stock `live.cfg` (which sets
    /// exactly these) unless the tournament overrides them through
    /// `settings.game_server.cvars`, which land in the reservation's config
    /// and are read by [`MapWinRules::from_cvars`]. A server with a
    /// customised `live.cfg` and no matching tournament cvars would be
    /// judged by the wrong rules; the portal emitting the round cvars it
    /// assumes into every config would remove that gap.
    fn default() -> Self {
        Self {
            max_rounds: 24,
            overtime: true,
            overtime_max_rounds: 6,
        }
    }
}

impl MapWinRules {
    /// Rules from a MatchZy config's `cvars` object (absent keys take the
    /// defaults). `None` when a cvar is present but not understood, or the
    /// map does not end at a clinch (`mp_match_can_clinch 0`): the score
    /// alone then cannot say the map was finished, so nothing is filled.
    #[must_use]
    pub fn from_cvars(cvars: Option<&serde_json::Value>) -> Option<Self> {
        let mut rules = Self::default();
        let Some(cvars) = cvars.and_then(serde_json::Value::as_object) else {
            return Some(rules);
        };
        let get = |key: &str| -> Option<Option<i64>> {
            match cvars.get(key) {
                None => Some(None),
                Some(v) => v
                    .as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                    .map(Some),
            }
        };
        let even_positive = |n: i64| n > 0 && n % 2 == 0;
        if let Some(n) = get("mp_maxrounds")? {
            if !even_positive(n) {
                return None;
            }
            rules.max_rounds = i32::try_from(n).ok()?;
        }
        if let Some(n) = get("mp_overtime_enable")? {
            rules.overtime = n != 0;
        }
        if let Some(n) = get("mp_overtime_maxrounds")? {
            if !even_positive(n) {
                return None;
            }
            rules.overtime_max_rounds = i32::try_from(n).ok()?;
        }
        if get("mp_match_can_clinch")? == Some(0) {
            return None;
        }
        Some(rules)
    }

    /// Whether `winner`-`loser` is the final score of a completed map: the
    /// winner reached the regulation threshold (`max_rounds / 2 + 1`) with
    /// the loser below the overtime line, or won an overtime by its exact
    /// margin. Anything else (a map stopped part-way) is `false`.
    #[must_use]
    pub fn is_completed(&self, winner: i32, loser: i32) -> bool {
        let half = self.max_rounds / 2;
        if winner <= loser || loser < 0 || half <= 0 {
            return false;
        }
        if winner == half + 1 && loser < half {
            return true;
        }
        let ot = self.overtime_max_rounds;
        if !self.overtime || ot <= 0 || ot % 2 != 0 {
            return false;
        }
        // Each overtime is `ot` rounds, `ot / 2` won per side to draw it:
        // overtime k (from 0) starts level at half + k*step (step = ot/2)
        // and is won by reaching half + k*step + step + 1 with the loser
        // still below half + (k+1)*step (MR3: 16-12..14, 19-15..17, ...).
        let step = ot / 2;
        let excess = winner - (half + step + 1);
        if excess < 0 || excess % step != 0 {
            return false;
        }
        let base = half + (excess / step) * step;
        loser >= base && loser < base + step
    }
}

/// What a map's demos come down to (see [`choose_map_demo`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MapDemoChoice<T> {
    /// None of the demos is a completed map.
    NoneCompleted,
    /// The completed demos agree on the winner: the longest of them.
    Chosen(T),
    /// The completed demos disagree on the winner, or for one of them the
    /// winner cannot be told: no demo stands for the map.
    Conflicting(Vec<T>),
}

/// Which of a map's several demos stands for it. A map can have more than
/// one (a partial demo from before a backup restore plus the full replay,
/// an aborted attempt plus the one that went to overtime).
///
/// Only a completed map counts ([`MapWinRules::is_completed`] on the final
/// score — a partial demo says nothing, however long it is); all completed
/// demos must agree on the winner; the longest of them is the map's real
/// end (a tie-break only). The series reconciler fills lost maps by this
/// rule and the demo validator checks claimed scores by it.
///
/// `score` is a demo's final score in any fixed orientation; `winner` names
/// the side that won it, `None` when it cannot be told.
pub(crate) fn choose_map_demo<T: Clone, W: PartialEq>(
    candidates: &[T],
    rules: &MapWinRules,
    score: impl Fn(&T) -> (i32, i32),
    winner: impl Fn(&T) -> Option<W>,
) -> MapDemoChoice<T> {
    let completed: Vec<&T> = candidates
        .iter()
        .filter(|c| {
            let (a, b) = score(c);
            rules.is_completed(a.max(b), a.min(b))
        })
        .collect();
    let Some(first) = completed.first() else {
        return MapDemoChoice::NoneCompleted;
    };
    let first_winner = winner(first);
    if first_winner.is_none() || completed.iter().any(|c| winner(c) != first_winner) {
        return MapDemoChoice::Conflicting(completed.into_iter().cloned().collect());
    }
    completed
        .into_iter()
        .max_by_key(|c| {
            let (a, b) = score(c);
            a.saturating_add(b)
        })
        .map_or(MapDemoChoice::NoneCompleted, |c| {
            MapDemoChoice::Chosen(c.clone())
        })
}

/// A demo's map result in registration terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DemoResult {
    s1: i32,
    s2: i32,
    winner: TournamentRegistrationId,
    duration: Option<i32>,
}

/// Fill the unfinished game rows of `match_` from parsed demos linked to it.
///
/// A demo is used for a game only when: it is parsed (metadata present);
/// its link names the game (or, unlinked by number, its map is the map of
/// exactly one unfinished game); its map is named and is the game's map (a
/// game with no map is never filled); its final score is a completed map
/// under `rules` ([`MapWinRules::is_completed`]: no draws, no maps stopped
/// part-way); and its team labels map to the registrations unambiguously
/// ([`demo_team1_is_participant1`]). Of several such demos for one game,
/// [`choose_map_demo`] decides: all must agree on the winner (else the game
/// is left alone); the longest is then used. Never touches a decided or terminal match. Best effort:
/// failures are logged and the game stays open.
pub async fn fill_lost_maps_from_demos(
    state: &AppState,
    match_: &TournamentMatch,
    games: &[TournamentMatchGame],
    rules: Option<MapWinRules>,
) -> DemoFill {
    let mut outcome = DemoFill::default();
    if match_.status.is_terminal() || match_.winner_registration_id.is_some() {
        return outcome;
    }
    let (Some(reg1), Some(reg2)) = (
        match_.participant1_registration_id,
        match_.participant2_registration_id,
    ) else {
        return outcome;
    };
    let open: Vec<&TournamentMatchGame> = games
        .iter()
        .filter(|g| g.winner_registration_id.is_none())
        .collect();
    if open.is_empty() {
        return outcome;
    }
    let demos = match state
        .demo_service
        .get_match_demos_with_data(match_.id, true, None)
        .await
    {
        Ok(demos) => demos,
        Err(e) => {
            tracing::warn!(match_id = %match_.id, error = %e,
                "demo fallback: linked demos unavailable");
            return outcome;
        }
    };
    if demos.is_empty() {
        return outcome;
    }

    // Each open game's parsed demos.
    let mut by_game: HashMap<
        TournamentMatchGameId,
        (&TournamentMatchGame, Vec<&DemoMatchLinkWithData>),
    > = HashMap::new();
    for data in &demos {
        let demo = &data.demo;
        let game = if let Some(n) = data.link.game_number {
            open.iter().find(|g| g.game_number == n).copied()
        } else {
            // Linked without a game number: only a map that is unique
            // among the open games identifies it.
            let map = demo.metadata.as_ref().map(|m| m.map_name.as_str());
            let mut candidates = open.iter().filter(|g| {
                map.is_some_and(|m| g.map_id.as_deref().is_some_and(|id| same_map(id, m)))
            });
            match (candidates.next(), candidates.next()) {
                (Some(g), None) => Some(*g),
                _ => None,
            }
        };
        let Some(game) = game else { continue };
        if demo.metadata.is_none() {
            // Not parsed yet: worth waiting for while it is fresh.
            if matches!(demo.status, DemoStatus::Pending | DemoStatus::Processing)
                && Utc::now() - demo.created_at < Duration::minutes(DEMO_PARSE_WAIT_MINUTES)
            {
                outcome.waiting = true;
            }
            continue;
        }
        by_game
            .entry(game.id)
            .or_insert_with(|| (game, Vec::new()))
            .1
            .push(data);
    }
    if by_game.is_empty() {
        return outcome;
    }
    let Some(rules) = rules else {
        tracing::warn!(match_id = %match_.id,
            "demo fallback: the match's round cvars are not understood, so a demo's score \
             cannot show its map finished; left for an admin");
        return outcome;
    };
    let (Some(roster1), Some(roster2)) = (
        roster(state, match_.id, reg1).await,
        roster(state, match_.id, reg2).await,
    ) else {
        return outcome;
    };
    let sides = Sides {
        reg1,
        reg2,
        roster1: &roster1,
        roster2: &roster2,
    };

    let mut per_game: Vec<_> = by_game.into_values().collect();
    per_game.sort_by_key(|(game, _)| game.game_number);
    for (game, candidates) in per_game {
        let Some(map_id) = game.map_id.as_deref().filter(|m| !m.trim().is_empty()) else {
            tracing::warn!(match_id = %match_.id, game_number = game.game_number,
                "demo fallback: the game has no map to check its demos against; left for an admin");
            continue;
        };
        // Completed demos of this game's map, in registration terms. A
        // partial demo (a restarted or abandoned attempt) says nothing,
        // however long it is.
        let results: Vec<DemoResult> = candidates
            .iter()
            .filter_map(|data| demo_result(match_.id, game, map_id, data, &rules, &sides))
            .collect();
        let chosen = match choose_map_demo(&results, &rules, |r| (r.s1, r.s2), |r| Some(r.winner)) {
            MapDemoChoice::Chosen(chosen) => chosen,
            MapDemoChoice::NoneCompleted => continue,
            MapDemoChoice::Conflicting(demos) => {
                tracing::warn!(match_id = %match_.id, game_number = game.game_number,
                    demos = demos.len(),
                    "demo fallback: completed demos of the game disagree on the winner; \
                     left for an admin");
                continue;
            }
        };
        match state
            .tournament_match_game_repo
            .submit_result(
                game.id,
                chosen.s1,
                chosen.s2,
                chosen.winner,
                chosen.duration,
                None,
            )
            .await
        {
            Ok(_) => {
                outcome.filled += 1;
                tracing::info!(match_id = %match_.id, game_number = game.game_number,
                    s1 = chosen.s1, s2 = chosen.s2,
                    "map result recovered from its demo (the server's map_result was lost)");
            }
            Err(e) => {
                tracing::warn!(match_id = %match_.id, game_number = game.game_number,
                    error = %e, "demo fallback: recording the map result failed");
            }
        }
    }
    outcome
}

/// The two registrations and their rosters.
struct Sides<'a> {
    reg1: TournamentRegistrationId,
    reg2: TournamentRegistrationId,
    roster1: &'a Roster,
    roster2: &'a Roster,
}

/// One demo's result for `game`, or `None` (logged) when the demo cannot
/// stand for the map: another map, not a completed map under `rules`, or
/// teams that do not map to the registrations unambiguously.
fn demo_result(
    match_id: TournamentMatchId,
    game: &TournamentMatchGame,
    map_id: &str,
    data: &DemoMatchLinkWithData,
    rules: &MapWinRules,
    sides: &Sides<'_>,
) -> Option<DemoResult> {
    let demo = &data.demo;
    let meta = demo.metadata.as_ref()?;
    if !same_map(map_id, &meta.map_name) {
        tracing::warn!(match_id = %match_id, game_number = game.game_number,
            demo_id = %demo.id, game_map = map_id, demo_map = %meta.map_name,
            "demo fallback: demo map differs from the game's; not used");
        return None;
    }
    let (hi, lo) = (
        meta.team1_score.max(meta.team2_score),
        meta.team1_score.min(meta.team2_score),
    );
    if !rules.is_completed(hi, lo) {
        tracing::info!(match_id = %match_id, game_number = game.game_number,
            demo_id = %demo.id, team1_score = meta.team1_score,
            team2_score = meta.team2_score, ?rules,
            "demo fallback: the demo's score is not a finished map; not used");
        return None;
    }
    if meta.team1_name.is_empty() || meta.team1_name == meta.team2_name {
        return None;
    }
    let on = |label: &str| -> Vec<&DemoPlayer> {
        data.players
            .iter()
            .filter(|p| p.team_name.as_deref().is_some_and(|t| t == label))
            .collect()
    };
    let Some(straight) = demo_team1_is_participant1(
        &on(&meta.team1_name),
        &on(&meta.team2_name),
        sides.roster1,
        sides.roster2,
    ) else {
        tracing::warn!(match_id = %match_id, game_number = game.game_number,
            demo_id = %demo.id,
            "demo fallback: demo teams do not map to the registrations unambiguously; not used");
        return None;
    };
    let (s1, s2) = if straight {
        (meta.team1_score, meta.team2_score)
    } else {
        (meta.team2_score, meta.team1_score)
    };
    Some(DemoResult {
        s1,
        s2,
        winner: if s1 > s2 { sides.reg1 } else { sides.reg2 },
        duration: meta.duration_seconds.and_then(|d| i32::try_from(d).ok()),
    })
}

#[cfg(test)]
mod tests {
    use super::{MapDemoChoice, MapWinRules, Roster, choose_map_demo, demo_team1_is_participant1};
    use chrono::Utc;
    use portal_core::ids::{DemoId, DemoPlayerId, PlayerId};
    use portal_domain::entities::{DemoPlayer, DemoPlayerStats};

    fn player(steam: &str, account: Option<PlayerId>) -> DemoPlayer {
        DemoPlayer {
            id: DemoPlayerId::new(),
            demo_id: DemoId::new(),
            steam_id: steam.to_string(),
            player_name: steam.to_string(),
            team_name: None,
            player_id: account,
            stats: DemoPlayerStats::default(),
            created_at: Utc::now(),
        }
    }

    fn roster(steams: &[&str], accounts: &[PlayerId]) -> Roster {
        Roster {
            players: accounts.iter().copied().collect(),
            steam_ids: steams.iter().map(ToString::to_string).collect(),
        }
    }

    #[test]
    fn maps_by_roster_not_by_label_order() {
        let r1 = roster(&["1", "2"], &[]);
        let r2 = roster(&["3", "4"], &[]);
        let (a, b, c, d) = (
            player("1", None),
            player("2", None),
            player("3", None),
            player("4", None),
        );
        assert_eq!(
            demo_team1_is_participant1(&[&a, &b], &[&c, &d], &r1, &r2),
            Some(true)
        );
        assert_eq!(
            demo_team1_is_participant1(&[&c, &d], &[&a, &b], &r1, &r2),
            Some(false)
        );
    }

    #[test]
    fn account_links_count_and_strangers_are_ignored() {
        let p1 = PlayerId::new();
        let r1 = roster(&[], &[p1]);
        let r2 = roster(&["9"], &[]);
        let linked = player("777", Some(p1));
        let ringer = player("555", None);
        let other = player("9", None);
        assert_eq!(
            demo_team1_is_participant1(&[&linked, &ringer], &[&other], &r1, &r2),
            Some(true)
        );
    }

    #[test]
    fn contradictions_and_one_sided_evidence_are_ambiguous() {
        let r1 = roster(&["1", "2"], &[]);
        let r2 = roster(&["3", "4"], &[]);
        let (a, b, c) = (player("1", None), player("2", None), player("3", None));
        let stranger = player("8", None);
        // A roster-1 player on each side.
        assert_eq!(demo_team1_is_participant1(&[&a, &c], &[&b], &r1, &r2), None);
        // Nobody recognisable on the second label.
        assert_eq!(
            demo_team1_is_participant1(&[&a], &[&stranger], &r1, &r2),
            None
        );
        // Both labels on the same registration.
        assert_eq!(demo_team1_is_participant1(&[&a], &[&b], &r1, &r2), None);
        // A player on both rosters carries no information.
        let shared = roster(&["1", "3"], &[]);
        assert_eq!(demo_team1_is_participant1(&[&a], &[&c], &shared, &r2), None);
    }

    #[test]
    fn only_finished_maps_count() {
        let mr12 = MapWinRules::default();
        // Regulation.
        assert!(mr12.is_completed(13, 0));
        assert!(mr12.is_completed(13, 11));
        // Stopped part-way, or not a reachable final score.
        assert!(!mr12.is_completed(7, 3));
        assert!(!mr12.is_completed(12, 11));
        assert!(!mr12.is_completed(13, 12));
        assert!(!mr12.is_completed(14, 10));
        assert!(!mr12.is_completed(13, 13));
        assert!(!mr12.is_completed(3, 7));
        // MR3 overtimes (+3 per side each): OT1 16-12..14, OT2 19-15..17,
        // OT3 22-18..20.
        assert!(mr12.is_completed(16, 12));
        assert!(mr12.is_completed(16, 14));
        assert!(!mr12.is_completed(16, 15));
        assert!(!mr12.is_completed(16, 11));
        assert!(!mr12.is_completed(15, 12));
        assert!(mr12.is_completed(19, 15));
        assert!(mr12.is_completed(19, 16));
        assert!(mr12.is_completed(19, 17));
        assert!(!mr12.is_completed(19, 18));
        assert!(!mr12.is_completed(19, 14));
        assert!(!mr12.is_completed(18, 15));
        assert!(mr12.is_completed(22, 18));
        assert!(mr12.is_completed(22, 19));
        assert!(mr12.is_completed(22, 20));
        assert!(!mr12.is_completed(22, 17));
        assert!(!mr12.is_completed(22, 21));
        // MR15 (30 rounds), MR3 OT: 16 in regulation, 19-15..17, 22-18..20.
        let mr15 = MapWinRules {
            max_rounds: 30,
            ..mr12
        };
        assert!(mr15.is_completed(16, 14));
        assert!(!mr15.is_completed(16, 15));
        assert!(mr15.is_completed(19, 15));
        assert!(mr15.is_completed(19, 17));
        assert!(!mr15.is_completed(19, 18));
        assert!(mr15.is_completed(22, 18));
        assert!(mr15.is_completed(22, 20));
        assert!(!mr15.is_completed(13, 5));
        // Two-round overtimes (MR1): 14-12, 15-13, ... ; 14-13 is not.
        let ot2 = MapWinRules {
            overtime_max_rounds: 2,
            ..mr12
        };
        assert!(ot2.is_completed(14, 12));
        assert!(ot2.is_completed(15, 13));
        assert!(!ot2.is_completed(14, 13));
        assert!(!ot2.is_completed(15, 12));
        // No overtime: only regulation wins.
        let no_ot = MapWinRules {
            overtime: false,
            ..mr12
        };
        assert!(!no_ot.is_completed(16, 14));
        assert!(no_ot.is_completed(13, 5));
        // MR8 short match.
        let mr8 = MapWinRules {
            max_rounds: 16,
            ..mr12
        };
        assert!(mr8.is_completed(9, 7));
        assert!(!mr8.is_completed(13, 7));
    }

    #[test]
    fn rules_come_from_the_config_cvars() {
        use serde_json::json;
        assert_eq!(MapWinRules::from_cvars(None), Some(MapWinRules::default()));
        assert_eq!(
            MapWinRules::from_cvars(Some(&json!({"tv_delay": "0"}))),
            Some(MapWinRules::default())
        );
        assert_eq!(
            MapWinRules::from_cvars(Some(&json!({
                "mp_maxrounds": "16", "mp_overtime_enable": "0", "mp_overtime_maxrounds": 4
            }))),
            Some(MapWinRules {
                max_rounds: 16,
                overtime: false,
                overtime_max_rounds: 4
            })
        );
        // Not understood, or no clinch: unsure, so nothing is filled.
        assert_eq!(
            MapWinRules::from_cvars(Some(&json!({"mp_maxrounds": "x"}))),
            None
        );
        assert_eq!(
            MapWinRules::from_cvars(Some(&json!({"mp_maxrounds": "25"}))),
            None
        );
        assert_eq!(
            MapWinRules::from_cvars(Some(&json!({"mp_match_can_clinch": "0"}))),
            None
        );
    }

    #[test]
    fn a_maps_demo_is_the_longest_completed_one_when_they_agree() {
        let rules = MapWinRules::default();
        // (score, winner): an aborted 11-10, the overtime 16-14, a 13-2.
        let pick =
            |demos: &[((i32, i32), Option<u8>)]| choose_map_demo(demos, &rules, |d| d.0, |d| d.1);
        assert_eq!(
            pick(&[((11, 10), Some(1)), ((16, 14), Some(1))]),
            MapDemoChoice::Chosen(((16, 14), Some(1)))
        );
        assert_eq!(
            pick(&[((11, 10), Some(1)), ((13, 2), Some(1))]),
            MapDemoChoice::Chosen(((13, 2), Some(1))),
            "completed beats longer"
        );
        assert_eq!(pick(&[((7, 3), Some(1))]), MapDemoChoice::NoneCompleted);
        assert_eq!(
            pick(&[((13, 5), Some(1)), ((3, 13), Some(2))]),
            MapDemoChoice::Conflicting(vec![((13, 5), Some(1)), ((3, 13), Some(2))])
        );
        assert_eq!(
            pick(&[((13, 5), None), ((7, 3), Some(1))]),
            MapDemoChoice::Conflicting(vec![((13, 5), None)]),
            "a completed demo whose winner cannot be told settles nothing"
        );
    }
}
