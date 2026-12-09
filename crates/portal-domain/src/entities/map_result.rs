//! Telling a finished map from one that stopped part-way.
//!
//! Also which of a map's several demos stands for it. Shared by the series reconciler
//! (filling lost map results), the demo validator (checking claimed scores)
//! and the lineup materializer (whose players a map's lineup holds).

use crate::entities::demo::Demo;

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
pub enum MapDemoChoice<T> {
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
pub fn choose_map_demo<T: Clone, W: PartialEq>(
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

/// The round a demo's recording starts at (1 = the map's first round).
///
/// From the parsed per-round scores: the score after a demo's earliest round,
/// summed over both teams. A demo recorded after a backup restore starts
/// part-way (the restored score carries on; assumed from how CS2 restores a
/// backup, not seen in a parsed demo yet); a map restarted from scratch
/// starts at 1 again. `None` when the demo carries no rounds.
#[must_use]
pub fn demo_first_round(demo: &Demo) -> Option<i32> {
    let rounds = demo.stats_json.as_ref()?.get("rounds")?.as_array()?;
    rounds
        .iter()
        .filter_map(|r| {
            let score = r.get("round_score")?.as_object()?;
            let sum: i64 = score.values().filter_map(serde_json::Value::as_i64).sum();
            i32::try_from(sum).ok()
        })
        .filter(|n| *n > 0)
        .min()
}
