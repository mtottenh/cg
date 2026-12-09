//! Which registration each team in a demo played for.
//!
//! A demo labels its two teams with names that have nothing to do with the
//! match's participant order. demo-stats calls whichever group started on CT
//! `team_1`; the scanner orders the metadata's `team1`/`team2` its own way.
//! So a demo's team 1 is participant 1 only by luck, and a side can never be
//! read off the label order.
//!
//! The mapping is instead decided from evidence about the players, keyed by
//! Steam ID or player ID: who the MatchZy config listed on each side, the
//! match's substitutions, the rosters as they stood when the map was played,
//! ad-hoc (PUG) team members, the individual registrant and declared lineups.
//! Each demo team gets the side its players' evidence points to, by weight,
//! and the mapping is used only when the two teams land on different sides by
//! a clear margin. Anything less is [`DemoSideMapping::Unresolved`], with the
//! reason, and nobody is placed by label.
//!
//! [`DemoSideFacts`] is the raw material the repository loads;
//! [`DemoSideFacts::evidence`] turns it into [`SideEvidence`] and
//! [`resolve_demo_team_sides`] decides. Both are pure so they can be tested
//! without a database.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use chrono::{DateTime, Duration, Utc};
use portal_core::ids::ServerReservationId;
use portal_core::{PlayerId, TournamentRegistrationId};
use serde_json::Value;

/// A registration side of a match: participant 1 or participant 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RegistrationSide {
    /// `participant1_registration_id`.
    One,
    /// `participant2_registration_id`.
    Two,
}

impl RegistrationSide {
    /// 1 or 2.
    #[must_use]
    pub const fn number(self) -> i32 {
        match self {
            Self::One => 1,
            Self::Two => 2,
        }
    }

    /// The other side.
    #[must_use]
    pub const fn other(self) -> Self {
        match self {
            Self::One => Self::Two,
            Self::Two => Self::One,
        }
    }
}

impl fmt::Display for RegistrationSide {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.number())
    }
}

/// Where a piece of side evidence came from, strongest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SideEvidenceSource {
    /// Listed on that side in the MatchZy config the server played.
    MatchConfig,
    /// Brought in for that side by an applied (or applying) substitution,
    /// whether a captain, an admin or a recorded console command added them.
    Substitution,
    /// The individual registrant of that side.
    Registrant,
    /// On that side's team-season roster when the map was played.
    Roster,
    /// A member of that side's ad-hoc (PUG) team.
    AdhocRoster,
    /// Named in that side's declared lineup.
    DeclaredLineup,
}

impl SideEvidenceSource {
    /// How much one player's piece of this evidence counts.
    ///
    /// What the server was told, and who was explicitly brought in for a
    /// side, outweigh a roster, which in turn outweighs a declared intention.
    #[must_use]
    pub const fn weight(self) -> u32 {
        match self {
            Self::MatchConfig | Self::Substitution | Self::Registrant => 4,
            Self::Roster | Self::AdhocRoster => 2,
            Self::DeclaredLineup => 1,
        }
    }

    /// Whether this evidence means the player is on the side's roster (for
    /// the lineup's `was_rostered`), as opposed to having played for it.
    #[must_use]
    pub const fn is_roster(self) -> bool {
        matches!(self, Self::Registrant | Self::Roster | Self::AdhocRoster)
    }
}

impl fmt::Display for SideEvidenceSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MatchConfig => "match_config",
            Self::Substitution => "substitution",
            Self::Registrant => "registrant",
            Self::Roster => "roster",
            Self::AdhocRoster => "adhoc_roster",
            Self::DeclaredLineup => "declared_lineup",
        })
    }
}

/// What a piece of evidence is about.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EvidenceKey {
    /// A Steam ID 64, as the config and the demo carry it.
    Steam(String),
    /// A portal player.
    Player(PlayerId),
}

/// One player belongs to one side, according to one source.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SideEvidence {
    pub key: EvidenceKey,
    pub side: RegistrationSide,
    pub source: SideEvidenceSource,
}

/// A demo player as the resolver needs them.
#[derive(Debug, Clone)]
pub struct DemoSidePlayer {
    pub steam_id: String,
    pub player_id: Option<PlayerId>,
    /// The demo's team label for the player (`team_name`).
    pub team_label: Option<String>,
}

/// One demo team's weighted evidence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LabelTally {
    pub label: String,
    /// Players with this label.
    pub players: usize,
    /// Of those, how many had any evidence.
    pub players_with_evidence: usize,
    /// Players with evidence for side 1.
    pub side1_players: usize,
    /// Players with evidence for side 2.
    pub side2_players: usize,
    /// Summed evidence weight for side 1.
    pub side1_weight: u32,
    /// Summed evidence weight for side 2.
    pub side2_weight: u32,
}

impl LabelTally {
    /// The side this team's evidence points to, if it clearly does.
    ///
    /// The winning weight must be at least [`CLEAR_MARGIN`] times the
    /// losing one, AND the winning side's evidence must come from enough
    /// distinct players ([`Self::min_supporting_players`]): one declared
    /// lineup row, or one stray Steam ID, does not decide a team.
    #[must_use]
    pub const fn decided_side(&self) -> Option<RegistrationSide> {
        let (a, b) = (self.side1_weight, self.side2_weight);
        let needed = self.min_supporting_players();
        if a > 0 && a >= b.saturating_mul(CLEAR_MARGIN) && a > b && self.side1_players >= needed {
            Some(RegistrationSide::One)
        } else if b > 0
            && b >= a.saturating_mul(CLEAR_MARGIN)
            && b > a
            && self.side2_players >= needed
        {
            Some(RegistrationSide::Two)
        } else {
            None
        }
    }

    /// Distinct players whose evidence must back the winning side:
    /// [`MIN_SUPPORTING_PLAYERS`], or a quarter of the team (rounded up),
    /// whichever is larger.
    #[must_use]
    pub const fn min_supporting_players(&self) -> usize {
        let quarter = self.players.div_ceil(4);
        if quarter > MIN_SUPPORTING_PLAYERS {
            quarter
        } else {
            MIN_SUPPORTING_PLAYERS
        }
    }
}

impl fmt::Display for LabelTally {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: side1={} side2={} ({} of {} players with evidence)",
            self.label,
            self.side1_weight,
            self.side2_weight,
            self.players_with_evidence,
            self.players
        )
    }
}

/// How many times the losing side's weight the winning side's must be.
pub const CLEAR_MARGIN: u32 = 2;

/// The fewest distinct players whose evidence may decide a demo team.
pub const MIN_SUPPORTING_PLAYERS: usize = 2;

/// The decision for a demo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DemoSideMapping {
    /// Each demo team label maps to a different registration side.
    Resolved {
        team_sides: BTreeMap<String, RegistrationSide>,
    },
    /// No safe mapping; nobody may be placed by label.
    Unresolved { reason: String },
}

/// The resolver's answer: the mapping, how it was reached, and the evidence
/// it used (for per-player questions).
#[derive(Debug, Clone)]
pub struct DemoSideResolution {
    pub mapping: DemoSideMapping,
    pub tallies: Vec<LabelTally>,
    evidence: HashMap<EvidenceKey, Vec<(RegistrationSide, SideEvidenceSource)>>,
}

impl DemoSideResolution {
    /// Whether the demo's teams were mapped to sides.
    #[must_use]
    pub const fn is_resolved(&self) -> bool {
        matches!(self.mapping, DemoSideMapping::Resolved { .. })
    }

    /// The reason the mapping failed, if it did.
    #[must_use]
    pub fn unresolved_reason(&self) -> Option<&str> {
        match &self.mapping {
            DemoSideMapping::Unresolved { reason } => Some(reason),
            DemoSideMapping::Resolved { .. } => None,
        }
    }

    /// The side a demo team label maps to.
    #[must_use]
    pub fn side_for_label(&self, label: &str) -> Option<RegistrationSide> {
        match &self.mapping {
            DemoSideMapping::Resolved { team_sides } => team_sides.get(label).copied(),
            DemoSideMapping::Unresolved { .. } => None,
        }
    }

    /// The tallies, one line, for logs and review text.
    #[must_use]
    pub fn summary(&self) -> String {
        let tallies: Vec<String> = self.tallies.iter().map(ToString::to_string).collect();
        match &self.mapping {
            DemoSideMapping::Resolved { team_sides } => {
                let map: Vec<String> = team_sides
                    .iter()
                    .map(|(label, side)| format!("{label}->side {side}"))
                    .collect();
                format!("resolved {} [{}]", map.join(", "), tallies.join("; "))
            }
            DemoSideMapping::Unresolved { reason } => {
                format!("unresolved: {reason} [{}]", tallies.join("; "))
            }
        }
    }

    fn evidence_for(
        &self,
        player: &DemoSidePlayer,
    ) -> impl Iterator<Item = &(RegistrationSide, SideEvidenceSource)> {
        let steam = self
            .evidence
            .get(&EvidenceKey::Steam(player.steam_id.trim().to_string()));
        let account = player
            .player_id
            .and_then(|p| self.evidence.get(&EvidenceKey::Player(p)));
        steam.into_iter().chain(account).flatten()
    }

    /// The one side the player's own evidence names, if it names exactly one.
    #[must_use]
    pub fn evidence_side(&self, player: &DemoSidePlayer) -> Option<RegistrationSide> {
        let sides: HashSet<RegistrationSide> =
            self.evidence_for(player).map(|(side, _)| *side).collect();
        let mut it = sides.into_iter();
        match (it.next(), it.next()) {
            (Some(side), None) => Some(side),
            _ => None,
        }
    }

    /// Where the player goes, and why.
    ///
    /// Resolved: the player's demo team decides, whatever their roster says
    /// (the lineup records who played, for whom). A player with no label
    /// falls back to their own evidence. Unresolved: only a player whose own
    /// evidence names exactly one side is placed; the rest get no side.
    #[must_use]
    pub fn place(&self, player: &DemoSidePlayer) -> Placement {
        if let Some(side) = player
            .team_label
            .as_deref()
            .and_then(|label| self.side_for_label(label))
        {
            return Placement::DemoTeam(side);
        }
        self.evidence_side(player)
            .map_or(Placement::Unplaced, Placement::OwnEvidence)
    }

    /// Whether the player was on `side`'s roster (team-season roster as of
    /// the map, ad-hoc team, or the registrant).
    #[must_use]
    pub fn rostered_on(&self, player: &DemoSidePlayer, side: RegistrationSide) -> bool {
        self.evidence_for(player)
            .any(|(s, source)| *s == side && source.is_roster())
    }
}

/// Where a demo player was placed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// By the mapping of their demo team.
    DemoTeam(RegistrationSide),
    /// By their own evidence, the mapping being unavailable.
    OwnEvidence(RegistrationSide),
    /// Nowhere.
    Unplaced,
}

impl Placement {
    /// The side, if placed.
    #[must_use]
    pub const fn side(self) -> Option<RegistrationSide> {
        match self {
            Self::DemoTeam(side) | Self::OwnEvidence(side) => Some(side),
            Self::Unplaced => None,
        }
    }
}

/// Map the demo's team labels to registration sides from player evidence.
///
/// Each player's evidence is counted once per (source, side). A team label
/// is decided when its weight for one side is at least [`CLEAR_MARGIN`]
/// times its weight for the other. The demo resolves only when there are
/// exactly two labels and they are decided to different sides. Labels are
/// compared exactly; a player without one counts for no team.
///
/// A 1v1 demo never resolves: each team is one player, below
/// [`MIN_SUPPORTING_PLAYERS`]. Each player is then placed by their own
/// evidence (the registrant, the config), and the validator checks the score
/// in either order rather than oriented.
#[must_use]
pub fn resolve_demo_team_sides(
    players: &[DemoSidePlayer],
    evidence: &[SideEvidence],
) -> DemoSideResolution {
    let mut index: HashMap<EvidenceKey, Vec<(RegistrationSide, SideEvidenceSource)>> =
        HashMap::new();
    for e in evidence {
        let key = match &e.key {
            EvidenceKey::Steam(s) => EvidenceKey::Steam(s.trim().to_string()),
            EvidenceKey::Player(p) => EvidenceKey::Player(*p),
        };
        let entry = index.entry(key).or_default();
        if !entry.contains(&(e.side, e.source)) {
            entry.push((e.side, e.source));
        }
    }
    let mut resolution = DemoSideResolution {
        mapping: DemoSideMapping::Unresolved {
            reason: String::new(),
        },
        tallies: Vec::new(),
        evidence: index,
    };

    let mut tallies: BTreeMap<String, LabelTally> = BTreeMap::new();
    for player in players {
        let Some(label) = player
            .team_label
            .as_deref()
            .map(str::trim)
            .filter(|l| !l.is_empty())
        else {
            continue;
        };
        // One vote per (side, source) per player, even when the Steam ID and
        // the account both carry it.
        let counted: HashSet<(RegistrationSide, SideEvidenceSource)> =
            resolution.evidence_for(player).copied().collect();
        let tally = tallies
            .entry(label.to_string())
            .or_insert_with(|| LabelTally {
                label: label.to_string(),
                ..LabelTally::default()
            });
        tally.players += 1;
        if !counted.is_empty() {
            tally.players_with_evidence += 1;
        }
        if counted
            .iter()
            .any(|(side, _)| *side == RegistrationSide::One)
        {
            tally.side1_players += 1;
        }
        if counted
            .iter()
            .any(|(side, _)| *side == RegistrationSide::Two)
        {
            tally.side2_players += 1;
        }
        for (side, source) in counted {
            match side {
                RegistrationSide::One => tally.side1_weight += source.weight(),
                RegistrationSide::Two => tally.side2_weight += source.weight(),
            }
        }
    }
    resolution.tallies = tallies.values().cloned().collect();

    resolution.mapping = decide(&resolution.tallies);
    resolution
}

fn decide(tallies: &[LabelTally]) -> DemoSideMapping {
    let unresolved = |reason: String| DemoSideMapping::Unresolved { reason };
    match tallies {
        [] => unresolved("the demo has no team labels".into()),
        [only] => unresolved(format!("the demo has one team label ({})", only.label)),
        [a, b] => match (a.decided_side(), b.decided_side()) {
            (Some(sa), Some(sb)) if sa != sb => DemoSideMapping::Resolved {
                team_sides: BTreeMap::from([(a.label.clone(), sa), (b.label.clone(), sb)]),
            },
            (Some(sa), Some(_)) => {
                unresolved(format!("both demo teams point to registration side {sa}"))
            }
            _ => {
                let undecided: Vec<&str> = [a, b]
                    .into_iter()
                    .filter(|t| t.decided_side().is_none())
                    .map(|t| t.label.as_str())
                    .collect();
                unresolved(format!(
                    "no clear side for demo team {}",
                    undecided.join(" or ")
                ))
            }
        },
        more => unresolved(format!(
            "the demo has {} team labels ({})",
            more.len(),
            more.iter()
                .map(|t| t.label.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

// ============================================================================
// Facts → evidence
// ============================================================================

/// One side of the match, as the evidence needs it.
#[derive(Debug, Clone)]
pub struct SideParticipant {
    pub registration_id: TournamentRegistrationId,
    /// The registrant, for an individual registration.
    pub player_id: Option<PlayerId>,
}

/// A server reservation of the match and the config it served.
#[derive(Debug, Clone)]
pub struct ReservationRosterFact {
    pub reservation_id: ServerReservationId,
    pub created_at: DateTime<Utc>,
    pub went_live_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    /// This reservation's server uploaded the demo being resolved.
    pub uploaded_this_demo: bool,
    pub match_config: Option<Value>,
}

/// A roster seat of one side's team season. A seat has one interval: a
/// player who left and came back has the later `joined_at`.
#[derive(Debug, Clone)]
pub struct RosterSpan {
    pub registration_id: TournamentRegistrationId,
    pub player_id: PlayerId,
    pub joined_at: DateTime<Utc>,
    pub left_at: Option<DateTime<Utc>>,
}

impl RosterSpan {
    /// Whether the seat was held at `at`.
    #[must_use]
    pub fn held_at(&self, at: DateTime<Utc>) -> bool {
        self.joined_at <= at && self.left_at.is_none_or(|left| left > at)
    }
}

/// A player listed for a side (ad-hoc member, substitute, declared).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SidePlayer {
    pub registration_id: TournamentRegistrationId,
    pub player_id: PlayerId,
}

/// Everything the evidence for one match is made of.
#[derive(Debug, Clone)]
pub struct DemoSideFacts {
    pub participant1: SideParticipant,
    pub participant2: SideParticipant,
    pub match_started_at: Option<DateTime<Utc>>,
    pub match_scheduled_at: Option<DateTime<Utc>>,
    /// `(game_number, started_at)` of the match's maps that started
    /// (`tournament_match_games.started_at`, stamped from MatchZy's
    /// per-map `going_live`).
    pub game_started_at: Vec<(i32, DateTime<Utc>)>,
    pub reservations: Vec<ReservationRosterFact>,
    pub roster_spans: Vec<RosterSpan>,
    pub adhoc_members: Vec<SidePlayer>,
    /// Incoming players of applied/applying substitutions.
    pub substitutes_in: Vec<SidePlayer>,
    /// Players of `declared` lineup rows.
    pub declared: Vec<SidePlayer>,
}

/// How long after a reservation completes a demo of it may still be dated.
const RESERVATION_GRACE_MINUTES: i64 = 60;

impl DemoSideFacts {
    fn side_of(&self, registration_id: TournamentRegistrationId) -> Option<RegistrationSide> {
        if registration_id == self.participant1.registration_id {
            Some(RegistrationSide::One)
        } else if registration_id == self.participant2.registration_id {
            Some(RegistrationSide::Two)
        } else {
            None
        }
    }

    /// The reservations that played the demo's map.
    ///
    /// The one whose server uploaded the demo, when known. Otherwise those
    /// that went live, narrowed to the ones whose time window holds the
    /// demo's date when that is known and narrows anything. A reservation
    /// that never went live (cancelled, failed, replaced) played nothing.
    #[must_use]
    pub fn played_reservations(
        &self,
        demo_at: Option<DateTime<Utc>>,
    ) -> Vec<&ReservationRosterFact> {
        let with_config = || {
            self.reservations
                .iter()
                .filter(|r| r.match_config.is_some())
        };
        let uploaded: Vec<_> = with_config().filter(|r| r.uploaded_this_demo).collect();
        if !uploaded.is_empty() {
            return uploaded;
        }
        let live: Vec<_> = with_config().filter(|r| r.went_live_at.is_some()).collect();
        let Some(t) = demo_at else { return live };
        let grace = Duration::minutes(RESERVATION_GRACE_MINUTES);
        let in_window: Vec<_> = live
            .iter()
            .copied()
            .filter(|r| r.created_at <= t && r.completed_at.is_none_or(|c| t <= c + grace))
            .collect();
        if in_window.is_empty() {
            live
        } else {
            in_window
        }
    }

    /// The moment roster membership is judged at, in order of preference:
    ///
    /// 1. the demo's own date (metadata `match_date`, from the file name);
    /// 2. when the map itself went live (`tournament_match_games.started_at`
    ///    for `game_number`);
    /// 3. the match's `started_at`, then its `scheduled_at`.
    ///
    /// The reservation's `went_live_at` is not used: it is restamped on every
    /// map's `going_live`, so for map 1 of a series it is a later map's time.
    /// `None` when there is no time at all; roster evidence is then unusable
    /// (judging it by today's roster is exactly what misplaced players after
    /// a roster change).
    #[must_use]
    pub fn as_of(
        &self,
        demo_at: Option<DateTime<Utc>>,
        game_number: Option<i32>,
    ) -> Option<DateTime<Utc>> {
        demo_at
            .or_else(|| {
                let game = game_number?;
                self.game_started_at
                    .iter()
                    .find(|(n, _)| *n == game)
                    .map(|(_, at)| *at)
            })
            .or(self.match_started_at)
            .or(self.match_scheduled_at)
    }

    /// The evidence for a demo dated `demo_at` (its metadata `match_date`)
    /// standing for map `game_number`, when known.
    #[must_use]
    pub fn evidence(
        &self,
        demo_at: Option<DateTime<Utc>>,
        game_number: Option<i32>,
    ) -> Vec<SideEvidence> {
        let as_of = self.as_of(demo_at, game_number);
        let mut out = Vec::new();
        let mut push = |key: EvidenceKey, side: RegistrationSide, source: SideEvidenceSource| {
            out.push(SideEvidence { key, side, source });
        };

        // MatchZy config rosters. A Steam ID listed on both sides across the
        // played reservations says nothing and is dropped.
        let mut config_sides: HashMap<String, HashSet<RegistrationSide>> = HashMap::new();
        for reservation in self.played_reservations(as_of) {
            for (steam, side) in self.config_rosters(reservation) {
                config_sides.entry(steam).or_default().insert(side);
            }
        }
        for (steam, sides) in config_sides {
            if let [side] = sides.into_iter().collect::<Vec<_>>()[..] {
                push(
                    EvidenceKey::Steam(steam),
                    side,
                    SideEvidenceSource::MatchConfig,
                );
            }
        }

        for sub in &self.substitutes_in {
            if let Some(side) = self.side_of(sub.registration_id) {
                push(
                    EvidenceKey::Player(sub.player_id),
                    side,
                    SideEvidenceSource::Substitution,
                );
            }
        }
        for (participant, side) in [
            (&self.participant1, RegistrationSide::One),
            (&self.participant2, RegistrationSide::Two),
        ] {
            if let Some(player) = participant.player_id {
                push(
                    EvidenceKey::Player(player),
                    side,
                    SideEvidenceSource::Registrant,
                );
            }
        }
        let held = |s: &&RosterSpan| as_of.is_some_and(|t| s.held_at(t));
        for span in self.roster_spans.iter().filter(held) {
            if let Some(side) = self.side_of(span.registration_id) {
                push(
                    EvidenceKey::Player(span.player_id),
                    side,
                    SideEvidenceSource::Roster,
                );
            }
        }
        for member in &self.adhoc_members {
            if let Some(side) = self.side_of(member.registration_id) {
                push(
                    EvidenceKey::Player(member.player_id),
                    side,
                    SideEvidenceSource::AdhocRoster,
                );
            }
        }
        for declared in &self.declared {
            if let Some(side) = self.side_of(declared.registration_id) {
                push(
                    EvidenceKey::Player(declared.player_id),
                    side,
                    SideEvidenceSource::DeclaredLineup,
                );
            }
        }
        out
    }

    /// `(steam64, side)` for every player in a reservation's config.
    ///
    /// The config's team `id` is the registration UUID
    /// (`game_server_flow::roster_for`), which decides the side. A config
    /// without ids falls back to position: the builder always puts
    /// participant 1 in `team1`. A team whose id names neither participant
    /// (the match's participants changed since) is skipped.
    fn config_rosters(
        &self,
        reservation: &ReservationRosterFact,
    ) -> Vec<(String, RegistrationSide)> {
        let Some(config) = reservation.match_config.as_ref() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (key, positional) in [
            ("team1", RegistrationSide::One),
            ("team2", RegistrationSide::Two),
        ] {
            let Some(team) = config.get(key) else {
                continue;
            };
            let side = match team.get("id").and_then(Value::as_str) {
                Some(id) => match id.parse::<TournamentRegistrationId>() {
                    Ok(reg) => match self.side_of(reg) {
                        Some(side) => side,
                        None => continue,
                    },
                    Err(_) => continue,
                },
                None => positional,
            };
            if let Some(players) = team.get("players").and_then(Value::as_object) {
                for steam in players.keys() {
                    let steam = steam.trim();
                    if !steam.is_empty() {
                        out.push((steam.to_string(), side));
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::many_single_char_names)]
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    fn at(h: u32, m: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 6, h, m, 0).unwrap()
    }

    fn player(steam: &str, label: &str, account: Option<PlayerId>) -> DemoSidePlayer {
        DemoSidePlayer {
            steam_id: steam.to_string(),
            player_id: account,
            team_label: Some(label.to_string()),
        }
    }

    struct Match {
        reg1: TournamentRegistrationId,
        reg2: TournamentRegistrationId,
    }

    impl Match {
        fn new() -> Self {
            Self {
                reg1: TournamentRegistrationId::new(),
                reg2: TournamentRegistrationId::new(),
            }
        }

        fn facts(&self) -> DemoSideFacts {
            DemoSideFacts {
                participant1: SideParticipant {
                    registration_id: self.reg1,
                    player_id: None,
                },
                participant2: SideParticipant {
                    registration_id: self.reg2,
                    player_id: None,
                },
                match_started_at: None,
                // Roster evidence needs a time; the tests' match is
                // scheduled before any of their maps.
                match_scheduled_at: Some(at(20, 0)),
                game_started_at: Vec::new(),
                reservations: Vec::new(),
                roster_spans: Vec::new(),
                adhoc_members: Vec::new(),
                substitutes_in: Vec::new(),
                declared: Vec::new(),
            }
        }

        fn config(&self, team1: &[&str], team2: &[&str]) -> Value {
            let players = |ids: &[&str]| -> Value {
                ids.iter()
                    .map(|s| ((*s).to_string(), json!("name")))
                    .collect::<serde_json::Map<_, _>>()
                    .into()
            };
            json!({
                "team1": { "id": self.reg1.to_string(), "name": "One", "players": players(team1) },
                "team2": { "id": self.reg2.to_string(), "name": "Two", "players": players(team2) },
            })
        }

        fn span(
            &self,
            side: RegistrationSide,
            player: PlayerId,
            joined: DateTime<Utc>,
            left: Option<DateTime<Utc>>,
        ) -> RosterSpan {
            RosterSpan {
                registration_id: if side == RegistrationSide::One {
                    self.reg1
                } else {
                    self.reg2
                },
                player_id: player,
                joined_at: joined,
                left_at: left,
            }
        }
    }

    fn reservation(config: Value, uploaded: bool) -> ReservationRosterFact {
        ReservationRosterFact {
            reservation_id: ServerReservationId::new(),
            created_at: at(20, 30),
            went_live_at: Some(at(20, 50)),
            completed_at: Some(at(22, 15)),
            uploaded_this_demo: uploaded,
            match_config: Some(config),
        }
    }

    fn resolve(
        facts: &DemoSideFacts,
        players: &[DemoSidePlayer],
        demo_at: Option<DateTime<Utc>>,
    ) -> DemoSideResolution {
        resolve_demo_team_sides(players, &facts.evidence(demo_at, None))
    }

    #[test]
    fn labels_listed_against_participant_order_still_map_by_players() {
        let m = Match::new();
        let mut facts = m.facts();
        // Participant 1's players are on the demo's "team_2" label.
        facts.reservations = vec![reservation(
            m.config(&["1", "2", "3"], &["4", "5", "6"]),
            true,
        )];
        let players = [
            player("1", "team_2", None),
            player("2", "team_2", None),
            player("3", "team_2", None),
            player("4", "team_1", None),
            player("5", "team_1", None),
            player("6", "team_1", None),
        ];
        let r = resolve(&facts, &players, None);
        assert!(r.is_resolved(), "{}", r.summary());
        assert_eq!(r.side_for_label("team_2"), Some(RegistrationSide::One));
        assert_eq!(r.side_for_label("team_1"), Some(RegistrationSide::Two));
    }

    /// Match 5 map 1 (2026-12-06): Kongu, unrostered on either side and
    /// added on the server by a raw `matchzy_addplayer` (no substitution
    /// row, not in the config), played with four of side 2's players. The
    /// demo named his group `team_1` and listed it first in the metadata.
    #[test]
    fn an_unrostered_sub_goes_with_his_demo_team() {
        let m = Match::new();
        let kongu = PlayerId::new();
        let mut facts = m.facts();
        facts.reservations = vec![reservation(
            m.config(
                &["d", "j", "k", "m", "r"],
                &["bg", "jd", "lo", "tt", "mi", "de"],
            ),
            true,
        )];
        // He left side 2's roster weeks before; he is rostered on a third
        // team (not part of the facts at all).
        facts.roster_spans = vec![m.span(
            RegistrationSide::Two,
            kongu,
            at(1, 0) - Duration::days(30),
            Some(at(1, 0) - Duration::days(18)),
        )];
        let players = [
            player("bg", "team_1", Some(PlayerId::new())),
            player("mi", "team_1", Some(PlayerId::new())),
            player("tt", "team_1", Some(PlayerId::new())),
            player("de", "team_1", Some(PlayerId::new())),
            player("kongu", "team_1", Some(kongu)),
            player("d", "team_2", Some(PlayerId::new())),
            player("j", "team_2", Some(PlayerId::new())),
            player("kw", "team_2", Some(PlayerId::new())),
            player("m", "team_2", Some(PlayerId::new())),
            player("r", "team_2", Some(PlayerId::new())),
        ];
        let r = resolve(&facts, &players, Some(at(20, 54)));
        assert!(r.is_resolved(), "{}", r.summary());
        assert_eq!(
            r.place(&players[4]),
            Placement::DemoTeam(RegistrationSide::Two)
        );
        assert!(
            !r.rostered_on(&players[4], RegistrationSide::Two),
            "he had left by then"
        );
        // Side 1's unlisted player goes with his team too.
        assert_eq!(
            r.place(&players[7]),
            Placement::DemoTeam(RegistrationSide::One)
        );
    }

    #[test]
    fn roster_membership_is_judged_as_of_the_map() {
        let m = Match::new();
        let mover = PlayerId::new();
        let (a, b, c, d) = (
            PlayerId::new(),
            PlayerId::new(),
            PlayerId::new(),
            PlayerId::new(),
        );
        let mut facts = m.facts();
        let long_ago = at(0, 0) - Duration::days(60);
        facts.roster_spans = vec![
            m.span(RegistrationSide::One, a, long_ago, None),
            m.span(RegistrationSide::One, b, long_ago, None),
            m.span(RegistrationSide::Two, c, long_ago, None),
            m.span(RegistrationSide::Two, d, long_ago, None),
            // On side 1 at the time, left afterwards...
            m.span(RegistrationSide::One, mover, long_ago, Some(at(23, 0))),
        ];
        let players = [
            player("a", "X", Some(a)),
            player("b", "X", Some(b)),
            player("mover", "X", Some(mover)),
            player("c", "Y", Some(c)),
            player("d", "Y", Some(d)),
        ];
        let r = resolve(&facts, &players, Some(at(21, 0)));
        assert!(r.is_resolved(), "{}", r.summary());
        assert!(
            r.rostered_on(&players[2], RegistrationSide::One),
            "rostered at the time"
        );
        // Without the demo's date, the map's own start is the anchor, not
        // the match's (later) start.
        facts.match_started_at = Some(at(23, 30));
        facts.game_started_at = vec![(1, at(21, 0)), (2, at(23, 30))];
        let by_map = resolve_demo_team_sides(&players, &facts.evidence(None, Some(1)));
        assert!(by_map.rostered_on(&players[2], RegistrationSide::One));
        let map2 = resolve_demo_team_sides(&players, &facts.evidence(None, Some(2)));
        assert!(
            !map2.rostered_on(&players[2], RegistrationSide::One),
            "gone by map 2"
        );

        // With no time at all, rosters say nothing (today's roster is not
        // a stand-in for the roster at the time).
        let mut timeless = facts.clone();
        timeless.match_started_at = None;
        timeless.match_scheduled_at = None;
        timeless.game_started_at.clear();
        let r = resolve_demo_team_sides(&players, &timeless.evidence(None, None));
        assert!(!r.is_resolved(), "{}", r.summary());
        assert!(!r.rostered_on(&players[0], RegistrationSide::One));

        // A player who joined side 2 only after the map is no evidence for it.
        let late = PlayerId::new();
        facts
            .roster_spans
            .push(m.span(RegistrationSide::Two, late, at(23, 30), None));
        let r = resolve(&facts, &[player("late", "Y", Some(late))], Some(at(21, 0)));
        assert_eq!(r.evidence_side(&player("late", "Y", Some(late))), None);
    }

    #[test]
    fn adhoc_and_individual_registrations_give_evidence() {
        let m = Match::new();
        let mut facts = m.facts();
        let (p1, p2, p3, p4) = (
            PlayerId::new(),
            PlayerId::new(),
            PlayerId::new(),
            PlayerId::new(),
        );
        facts.adhoc_members = vec![
            SidePlayer {
                registration_id: m.reg1,
                player_id: p1,
            },
            SidePlayer {
                registration_id: m.reg1,
                player_id: p2,
            },
            SidePlayer {
                registration_id: m.reg2,
                player_id: p3,
            },
        ];
        facts.participant2.player_id = Some(p4);
        let players = [
            player("1", "B", Some(p1)),
            player("2", "B", Some(p2)),
            player("3", "A", Some(p3)),
            player("4", "A", Some(p4)),
        ];
        let r = resolve(&facts, &players, None);
        assert!(r.is_resolved(), "{}", r.summary());
        assert_eq!(r.side_for_label("B"), Some(RegistrationSide::One));
        assert_eq!(r.side_for_label("A"), Some(RegistrationSide::Two));
        assert!(r.rostered_on(&players[0], RegistrationSide::One));
        assert!(
            r.rostered_on(&players[3], RegistrationSide::Two),
            "the registrant"
        );
    }

    #[test]
    fn conflicting_evidence_without_a_clear_margin_is_unresolved() {
        let m = Match::new();
        let mut facts = m.facts();
        let ps: Vec<PlayerId> = (0..4).map(|_| PlayerId::new()).collect();
        let long_ago = at(0, 0) - Duration::days(60);
        facts.roster_spans = vec![
            m.span(RegistrationSide::One, ps[0], long_ago, None),
            m.span(RegistrationSide::Two, ps[1], long_ago, None),
            m.span(RegistrationSide::Two, ps[2], long_ago, None),
            m.span(RegistrationSide::Two, ps[3], long_ago, None),
        ];
        // Label X: one player of each side -> 2 vs 2, no margin.
        let players = [
            player("0", "X", Some(ps[0])),
            player("1", "X", Some(ps[1])),
            player("2", "Y", Some(ps[2])),
            player("3", "Y", Some(ps[3])),
        ];
        let r = resolve(&facts, &players, None);
        assert!(!r.is_resolved());
        assert!(
            r.unresolved_reason()
                .unwrap()
                .contains("no clear side for demo team X"),
            "{}",
            r.summary()
        );
        // Nobody is placed by label; each by their own evidence.
        assert_eq!(
            r.place(&players[0]),
            Placement::OwnEvidence(RegistrationSide::One)
        );
        assert_eq!(
            r.place(&players[1]),
            Placement::OwnEvidence(RegistrationSide::Two)
        );

        // Stronger evidence outweighs: the config lists player 1 on side 1.
        facts.reservations = vec![reservation(m.config(&["1"], &[]), true)];
        let r = resolve(&facts, &players, None);
        // X: side1 = 2 (roster p0) + 4 (config p1) = 6, side2 = 2 -> side 1.
        assert_eq!(
            r.side_for_label("X"),
            Some(RegistrationSide::One),
            "{}",
            r.summary()
        );
    }

    #[test]
    fn no_evidence_is_unresolved_and_places_nobody() {
        let m = Match::new();
        let facts = m.facts();
        let players = [
            player("1", "team_1", Some(PlayerId::new())),
            player("2", "team_2", None),
        ];
        let r = resolve(&facts, &players, None);
        assert!(!r.is_resolved());
        assert_eq!(r.place(&players[0]), Placement::Unplaced);
        assert_eq!(r.place(&players[1]), Placement::Unplaced);
    }

    #[test]
    fn both_demo_teams_on_one_side_is_unresolved() {
        let m = Match::new();
        let mut facts = m.facts();
        facts.reservations = vec![reservation(m.config(&["1", "2", "3", "4"], &[]), true)];
        let players = [
            player("1", "A", None),
            player("2", "A", None),
            player("3", "B", None),
            player("4", "B", None),
        ];
        let r = resolve(&facts, &players, None);
        assert!(!r.is_resolved());
        assert!(
            r.unresolved_reason().unwrap().contains("both demo teams"),
            "{}",
            r.summary()
        );
    }

    #[test]
    fn more_than_two_labels_is_unresolved() {
        let m = Match::new();
        let mut facts = m.facts();
        facts.reservations = vec![reservation(m.config(&["1"], &["2"]), true)];
        let players = [
            player("1", "A", None),
            player("2", "B", None),
            player("3", "C", None),
        ];
        let r = resolve(&facts, &players, None);
        assert!(!r.is_resolved());
        assert_eq!(
            r.place(&players[0]),
            Placement::OwnEvidence(RegistrationSide::One)
        );
    }

    #[test]
    fn a_substitution_names_the_side_it_was_made_for() {
        let m = Match::new();
        let sub = PlayerId::new();
        let mut facts = m.facts();
        facts.substitutes_in = vec![SidePlayer {
            registration_id: m.reg2,
            player_id: sub,
        }];
        let r = resolve(&facts, &[], None);
        assert_eq!(
            r.evidence_side(&player("x", "A", Some(sub))),
            Some(RegistrationSide::Two)
        );
        assert!(!r.rostered_on(&player("x", "A", Some(sub)), RegistrationSide::Two));
    }

    #[test]
    fn the_reservation_that_played_the_demo_is_chosen() {
        let m = Match::new();
        let mut facts = m.facts();
        let mut cancelled = reservation(m.config(&["1"], &["2"]), false);
        cancelled.went_live_at = None;
        // A replacement that went live, with the sides listed the other way.
        let played = reservation(m.config(&["2"], &["1"]), false);
        facts.reservations = vec![cancelled, played];
        let ev = facts.evidence(Some(at(21, 0)), None);
        assert!(ev.contains(&SideEvidence {
            key: EvidenceKey::Steam("2".into()),
            side: RegistrationSide::One,
            source: SideEvidenceSource::MatchConfig
        }));
        assert_eq!(
            ev.len(),
            2,
            "only the reservation that went live counts: {ev:?}"
        );

        // The uploader wins over a reservation that merely went live.
        let mut other = reservation(m.config(&["1"], &["2"]), false);
        other.uploaded_this_demo = true;
        facts.reservations.push(other);
        let ev = facts.evidence(Some(at(21, 0)), None);
        assert!(ev.contains(&SideEvidence {
            key: EvidenceKey::Steam("1".into()),
            side: RegistrationSide::One,
            source: SideEvidenceSource::MatchConfig
        }));
    }

    #[test]
    fn a_config_team_for_another_registration_is_ignored() {
        let m = Match::new();
        let mut facts = m.facts();
        let stranger = TournamentRegistrationId::new();
        facts.reservations = vec![reservation(
            json!({
                "team1": { "id": stranger.to_string(), "players": { "1": "a" } },
                "team2": { "id": m.reg1.to_string(), "players": { "2": "b" } },
            }),
            true,
        )];
        let ev = facts.evidence(None, None);
        assert_eq!(
            ev,
            vec![SideEvidence {
                key: EvidenceKey::Steam("2".into()),
                side: RegistrationSide::One,
                source: SideEvidenceSource::MatchConfig
            }]
        );
    }

    #[test]
    fn one_players_evidence_does_not_decide_a_team() {
        let m = Match::new();
        let mut facts = m.facts();
        let (a, b) = (PlayerId::new(), PlayerId::new());
        // One declared row per label: weight > 0 against 0, but one player.
        facts.declared = vec![
            SidePlayer {
                registration_id: m.reg1,
                player_id: a,
            },
            SidePlayer {
                registration_id: m.reg2,
                player_id: b,
            },
        ];
        let players = [
            player("1", "X", Some(a)),
            player("2", "X", None),
            player("3", "Y", Some(b)),
            player("4", "Y", None),
        ];
        let r = resolve(&facts, &players, None);
        assert!(!r.is_resolved(), "{}", r.summary());
        // The player's own evidence still places him when unresolved.
        assert_eq!(
            r.place(&players[0]),
            Placement::OwnEvidence(RegistrationSide::One)
        );
    }

    #[test]
    fn a_large_team_needs_a_quarter_of_its_players_as_evidence() {
        let tally = |players, side1_players| LabelTally {
            label: "X".into(),
            players,
            players_with_evidence: side1_players,
            side1_players,
            side2_players: 0,
            side1_weight: 8,
            side2_weight: 0,
        };
        assert_eq!(tally(5, 2).decided_side(), Some(RegistrationSide::One));
        assert_eq!(tally(5, 1).decided_side(), None, "minimum two players");
        assert_eq!(tally(9, 2).decided_side(), None, "a quarter of 9 is 3");
        assert_eq!(tally(9, 3).decided_side(), Some(RegistrationSide::One));
    }
}
