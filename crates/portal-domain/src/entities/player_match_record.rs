//! A player's win/loss record, derived from the per-match ledger.
//!
//! `player_match_stats_applied` holds one row per (player, match) the
//! player is credited with: the outcome, the registration they played for,
//! and when the match was completed. The profile counters (`matches_played`,
//! `wins`, `losses`, `draws`, `win_streak`, `best_win_streak`,
//! `first_match_at`, `last_match_at`) are DERIVED from those rows
//! ([`derive_player_record`]), never incremented blindly, so a lineup built
//! after completion, a player moved side, or a changed winner is corrected
//! by reconciling the match ([`intended_match_records`]) and recomputing its
//! players.
//!
//! Who is credited, and with what, is the definition the completion saga's
//! stats step always used:
//! - only a `completed` match with a winner and a loser, outside PUGs
//!   (forfeits and PUGs never touch profiles);
//! - for each of the two registrations, the players of its lineup from the
//!   single most authoritative lineup source present (demo, then admin,
//!   then evidence, then declared — `distinct_participants`), else the
//!   registration's own player (individual registrations);
//! - the winner registration's players win, the loser's lose. No path
//!   records a draw today (`Draw` exists for the column's sake).
//!
//! A player found on both sides is credited with neither (logged by the
//! caller): the outcome is not theirs to have.

use chrono::{DateTime, Utc};
use portal_core::types::TournamentMatchStatus;
use portal_core::{DomainError, GameId, PlayerId, TournamentMatchId, TournamentRegistrationId};
use std::fmt;
use std::str::FromStr;

/// A player's outcome of one match.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MatchOutcome {
    Win,
    Loss,
    Draw,
}

impl MatchOutcome {
    /// The column value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Win => "win",
            Self::Loss => "loss",
            Self::Draw => "draw",
        }
    }
}

impl fmt::Display for MatchOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MatchOutcome {
    type Err = DomainError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "win" => Ok(Self::Win),
            "loss" => Ok(Self::Loss),
            "draw" => Ok(Self::Draw),
            other => Err(DomainError::internal(format!(
                "unknown match outcome '{other}'"
            ))),
        }
    }
}

/// One registration of a match and the players credited for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditedSide {
    pub registration_id: TournamentRegistrationId,
    pub players: Vec<PlayerId>,
}

/// What a match's records are derived from.
#[derive(Debug, Clone)]
pub struct MatchRecordFacts {
    pub match_id: TournamentMatchId,
    pub game_id: GameId,
    pub status: TournamentMatchStatus,
    pub is_pug: bool,
    pub winner_registration_id: Option<TournamentRegistrationId>,
    pub loser_registration_id: Option<TournamentRegistrationId>,
    pub completed_at: Option<DateTime<Utc>>,
    /// The credited players of each participant registration.
    pub sides: Vec<CreditedSide>,
}

/// One player's intended ledger row for a match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchRecord {
    pub player_id: PlayerId,
    pub registration_id: TournamentRegistrationId,
    pub outcome: MatchOutcome,
}

/// What a match's ledger rows should be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntendedRecords {
    /// Leave the match's rows as they are: its result is under dispute, so
    /// the ruling (which reconciles again) decides.
    Leave,
    /// Exactly these rows (empty: the match credits nobody).
    Set(Vec<MatchRecord>),
}

/// The rows a match should have in the ledger (see the module docs).
#[must_use]
pub fn intended_match_records(facts: &MatchRecordFacts) -> IntendedRecords {
    if facts.status == TournamentMatchStatus::Disputed {
        return IntendedRecords::Leave;
    }
    let (Some(winner), Some(loser)) = (facts.winner_registration_id, facts.loser_registration_id)
    else {
        return IntendedRecords::Set(Vec::new());
    };
    if facts.status != TournamentMatchStatus::Completed || facts.is_pug || winner == loser {
        return IntendedRecords::Set(Vec::new());
    }
    let side = |reg: TournamentRegistrationId| {
        facts
            .sides
            .iter()
            .filter(|s| s.registration_id == reg)
            .flat_map(|s| s.players.iter().copied())
            .collect::<Vec<_>>()
    };
    let (won, lost) = (side(winner), side(loser));
    let mut records = Vec::new();
    for (players, other, registration_id, outcome) in [
        (&won, &lost, winner, MatchOutcome::Win),
        (&lost, &won, loser, MatchOutcome::Loss),
    ] {
        for &player_id in players {
            if other.contains(&player_id)
                || records
                    .iter()
                    .any(|r: &MatchRecord| r.player_id == player_id)
            {
                continue;
            }
            records.push(MatchRecord {
                player_id,
                registration_id,
                outcome,
            });
        }
    }
    IntendedRecords::Set(records)
}

/// Players a match credits on both sides (left out of its records).
#[must_use]
pub fn players_on_both_sides(facts: &MatchRecordFacts) -> Vec<PlayerId> {
    let mut seen: Vec<(PlayerId, TournamentRegistrationId)> = Vec::new();
    let mut both = Vec::new();
    for side in &facts.sides {
        for &p in &side.players {
            if seen
                .iter()
                .any(|&(q, reg)| q == p && reg != side.registration_id)
                && !both.contains(&p)
            {
                both.push(p);
            }
            seen.push((p, side.registration_id));
        }
    }
    both
}

/// One ledger row of a player, as the record is derived from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerEntry {
    pub match_id: TournamentMatchId,
    /// `None` only on a row the backfill could not decide: it counts as a
    /// match played, neither won nor lost (and breaks a win streak).
    pub outcome: Option<MatchOutcome>,
    /// When the match was completed (when the row was applied, for a row
    /// that never learned it).
    pub at: DateTime<Utc>,
}

/// A player's derived record for one game.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlayerRecord {
    pub matches_played: i32,
    pub wins: i32,
    pub losses: i32,
    pub draws: i32,
    /// Consecutive wins ending at the latest match.
    pub win_streak: i32,
    pub best_win_streak: i32,
    pub first_match_at: Option<DateTime<Utc>>,
    pub last_match_at: Option<DateTime<Utc>>,
}

/// Derive a player's record from their ledger rows, in completion order
/// (ties by match id, so the result never depends on the read order).
#[must_use]
pub fn derive_player_record(entries: &[LedgerEntry]) -> PlayerRecord {
    let mut ordered: Vec<&LedgerEntry> = entries.iter().collect();
    ordered.sort_by(|a, b| {
        a.at.cmp(&b.at)
            .then_with(|| a.match_id.as_uuid().cmp(&b.match_id.as_uuid()))
    });
    let mut record = PlayerRecord::default();
    for e in ordered {
        record.matches_played += 1;
        match e.outcome {
            Some(MatchOutcome::Win) => {
                record.wins += 1;
                record.win_streak += 1;
                record.best_win_streak = record.best_win_streak.max(record.win_streak);
            }
            Some(MatchOutcome::Loss) => {
                record.losses += 1;
                record.win_streak = 0;
            }
            Some(MatchOutcome::Draw) => {
                record.draws += 1;
                record.win_streak = 0;
            }
            None => record.win_streak = 0,
        }
        record.first_match_at = Some(record.first_match_at.map_or(e.at, |t| t.min(e.at)));
        record.last_match_at = Some(record.last_match_at.map_or(e.at, |t| t.max(e.at)));
    }
    record
}

/// A player's record before and after a reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerRecordChange {
    pub player_id: PlayerId,
    pub game_id: GameId,
    pub before: PlayerRecord,
    pub after: PlayerRecord,
}

impl PlayerRecordChange {
    /// Whether the reconciliation changed the record.
    #[must_use]
    pub fn changed(&self) -> bool {
        self.before != self.after
    }
}

/// What reconciling one match did (or, on a dry run, would do).
#[derive(Debug, Clone, Default)]
pub struct MatchRecordsReconciliation {
    pub match_id: Option<TournamentMatchId>,
    /// The match is under dispute: its rows were left alone.
    pub left_alone: bool,
    /// Ledger rows added (or revived), changed (outcome or side) and voided.
    pub added: usize,
    pub changed: usize,
    pub removed: usize,
    /// The match's rows after reconciling.
    pub records: Vec<MatchRecord>,
    /// Every player whose record was recomputed.
    pub players: Vec<PlayerRecordChange>,
}

/// One player's demo-lineup slot on one map, before and after a rebuild
/// (`None`: no row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineupRowChange {
    pub player_id: PlayerId,
    pub game_number: Option<i32>,
    pub before: Option<TournamentRegistrationId>,
    pub after: Option<TournamentRegistrationId>,
}

/// What rebuilding a match's demo lineups would do: the lineup rows that
/// change, and the record reconciliation that follows.
#[derive(Debug, Clone, Default)]
pub struct LineupRebuildPreview {
    pub lineup: Vec<LineupRowChange>,
    pub records: MatchRecordsReconciliation,
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn facts(
        status: TournamentMatchStatus,
        winner: TournamentRegistrationId,
        loser: TournamentRegistrationId,
        sides: Vec<CreditedSide>,
    ) -> MatchRecordFacts {
        MatchRecordFacts {
            match_id: TournamentMatchId::new(),
            game_id: GameId::new(),
            status,
            is_pug: false,
            winner_registration_id: Some(winner),
            loser_registration_id: Some(loser),
            completed_at: None,
            sides,
        }
    }

    #[test]
    fn winners_win_losers_lose_and_a_player_on_both_sides_gets_neither() {
        let (r1, r2) = (
            TournamentRegistrationId::new(),
            TournamentRegistrationId::new(),
        );
        let (a, b, both) = (PlayerId::new(), PlayerId::new(), PlayerId::new());
        let f = facts(
            TournamentMatchStatus::Completed,
            r2,
            r1,
            vec![
                CreditedSide {
                    registration_id: r1,
                    players: vec![a, both],
                },
                CreditedSide {
                    registration_id: r2,
                    players: vec![b, both],
                },
            ],
        );
        let IntendedRecords::Set(records) = intended_match_records(&f) else {
            panic!("expected records");
        };
        assert_eq!(
            records,
            vec![
                MatchRecord {
                    player_id: b,
                    registration_id: r2,
                    outcome: MatchOutcome::Win
                },
                MatchRecord {
                    player_id: a,
                    registration_id: r1,
                    outcome: MatchOutcome::Loss
                },
            ]
        );
        assert_eq!(players_on_both_sides(&f), vec![both]);
    }

    #[test]
    fn only_completed_non_pug_matches_credit_anyone_and_disputes_are_left() {
        let (r1, r2) = (
            TournamentRegistrationId::new(),
            TournamentRegistrationId::new(),
        );
        let sides = vec![CreditedSide {
            registration_id: r1,
            players: vec![PlayerId::new()],
        }];
        for status in [
            TournamentMatchStatus::Forfeit,
            TournamentMatchStatus::Cancelled,
            TournamentMatchStatus::Ready,
        ] {
            assert_eq!(
                intended_match_records(&facts(status, r1, r2, sides.clone())),
                IntendedRecords::Set(Vec::new())
            );
        }
        assert_eq!(
            intended_match_records(&facts(
                TournamentMatchStatus::Disputed,
                r1,
                r2,
                sides.clone()
            )),
            IntendedRecords::Leave
        );
        let mut pug = facts(TournamentMatchStatus::Completed, r1, r2, sides);
        pug.is_pug = true;
        assert_eq!(
            intended_match_records(&pug),
            IntendedRecords::Set(Vec::new())
        );
    }

    #[test]
    fn streaks_follow_completion_order_not_read_order() {
        let at = |d: u32| Utc.with_ymd_and_hms(2026, 12, d, 20, 0, 0).unwrap();
        let entry = |d, outcome| LedgerEntry {
            match_id: TournamentMatchId::new(),
            outcome: Some(outcome),
            at: at(d),
        };
        // Read newest first: W(5) L(3) W(4) W(1) W(2) — in order W W L W W.
        let entries = vec![
            entry(5, MatchOutcome::Win),
            entry(3, MatchOutcome::Loss),
            entry(4, MatchOutcome::Win),
            entry(1, MatchOutcome::Win),
            entry(2, MatchOutcome::Win),
        ];
        let r = derive_player_record(&entries);
        assert_eq!((r.matches_played, r.wins, r.losses), (5, 4, 1));
        assert_eq!((r.win_streak, r.best_win_streak), (2, 2));
        assert_eq!(
            (r.first_match_at, r.last_match_at),
            (Some(at(1)), Some(at(5)))
        );

        // A trailing loss ends the streak; the best stays.
        let mut more = entries;
        more.push(entry(6, MatchOutcome::Loss));
        let r = derive_player_record(&more);
        assert_eq!((r.win_streak, r.best_win_streak), (0, 2));
        assert_eq!(derive_player_record(&[]), PlayerRecord::default());
    }
}
