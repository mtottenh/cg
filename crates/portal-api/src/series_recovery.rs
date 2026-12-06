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
use portal_core::ids::{PlayerId, TournamentMatchId, TournamentRegistrationId};
use portal_core::types::DemoStatus;
use portal_domain::entities::{DemoPlayer, TournamentMatch, TournamentMatchGame};
use portal_domain::repositories::TournamentMatchGameRepository;
use std::collections::HashSet;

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
    a.trim().eq_ignore_ascii_case(b.trim())
}

/// Fill the unfinished game rows of `match_` from parsed demos linked to it.
///
/// A demo is used for a game only when: it is parsed (metadata present);
/// its link names the game (or, unlinked by number, its map is the map of
/// exactly one unfinished game); its map agrees with the game's map; the
/// map was not drawn; and its team labels map to the registrations
/// unambiguously ([`demo_team1_is_participant1`]). Best effort: failures
/// are logged and the game stays open.
pub async fn fill_lost_maps_from_demos(
    state: &AppState,
    match_: &TournamentMatch,
    games: &[TournamentMatchGame],
) -> DemoFill {
    let mut outcome = DemoFill::default();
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
    let (Some(roster1), Some(roster2)) = (
        roster(state, match_.id, reg1).await,
        roster(state, match_.id, reg2).await,
    ) else {
        return outcome;
    };

    let mut filled_games = HashSet::new();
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
        if filled_games.contains(&game.id) {
            continue;
        }

        let Some(meta) = demo.metadata.as_ref() else {
            // Not parsed yet: worth waiting for while it is fresh.
            if matches!(demo.status, DemoStatus::Pending | DemoStatus::Processing)
                && Utc::now() - demo.created_at < Duration::minutes(DEMO_PARSE_WAIT_MINUTES)
            {
                outcome.waiting = true;
            }
            continue;
        };
        if let Some(map_id) = game.map_id.as_deref()
            && !meta.map_name.trim().is_empty()
            && !same_map(map_id, &meta.map_name)
        {
            tracing::warn!(match_id = %match_.id, game_number = game.game_number,
                demo_id = %demo.id, game_map = map_id, demo_map = %meta.map_name,
                "demo fallback: demo map differs from the game's; left for an admin");
            continue;
        }
        if meta.team1_score == meta.team2_score {
            continue;
        }
        let on = |label: &str| -> Vec<&DemoPlayer> {
            data.players
                .iter()
                .filter(|p| p.team_name.as_deref().is_some_and(|t| t == label))
                .collect()
        };
        if meta.team1_name.is_empty() || meta.team1_name == meta.team2_name {
            continue;
        }
        let Some(straight) = demo_team1_is_participant1(
            &on(&meta.team1_name),
            &on(&meta.team2_name),
            &roster1,
            &roster2,
        ) else {
            tracing::warn!(match_id = %match_.id, game_number = game.game_number,
                demo_id = %demo.id,
                "demo fallback: demo teams do not map to the registrations unambiguously; \
                 left for an admin");
            continue;
        };
        let (s1, s2) = if straight {
            (meta.team1_score, meta.team2_score)
        } else {
            (meta.team2_score, meta.team1_score)
        };
        let winner = if s1 > s2 { reg1 } else { reg2 };
        let duration = meta.duration_seconds.and_then(|d| i32::try_from(d).ok());
        match state
            .tournament_match_game_repo
            .submit_result(game.id, s1, s2, winner, duration, None)
            .await
        {
            Ok(_) => {
                filled_games.insert(game.id);
                outcome.filled += 1;
                tracing::info!(match_id = %match_.id, game_number = game.game_number,
                    demo_id = %demo.id, s1, s2,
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

#[cfg(test)]
mod tests {
    use super::{Roster, demo_team1_is_participant1};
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
}
