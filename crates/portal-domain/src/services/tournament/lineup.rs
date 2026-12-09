//! Lineup service — provisional declaration write path (Phase B) and locking.
//!
//! A captain declares a provisional lineup for their registration. The
//! declaration is optional (§0b Q2): the system is correct even if nobody
//! declares, because the authoritative lineup is derived from the demo (Phase C).
//!
//! Authorization (who may declare) is enforced at the API layer via
//! `require_registration_actor` — the same captain/owner/delegate model as
//! check-in (P-24). This service assumes the caller is already authorized and
//! enforces only domain invariants.

use portal_core::types::{ParticipationStatus, TournamentMatchStatus};
use portal_core::{DomainError, PlayerId, TournamentMatchId, TournamentRegistrationId, UserId};
use std::sync::Arc;
use tracing::{info, warn};

use crate::entities::demo::{Demo, DemoPlayer};
use crate::entities::demo_sides::{DemoSideResolution, Placement, RegistrationSide};
use crate::entities::map_result::{MapDemoChoice, MapWinRules, choose_map_demo, demo_first_round};
use crate::entities::match_lineup::{
    DeclareLineupCommand, LineupPlayerInput, MatchLineup, MatchLineupWithPlayers,
};
use crate::repositories::demo_sides::DemoSideEvidenceRepository;
use crate::repositories::league_team::LeagueTeamMemberRepository;
use crate::repositories::match_lineup::{
    MatchLineupRepository, MaterializeDemoLineup, ReplaceDemoGameLineup,
};
use crate::repositories::tournament::{
    TournamentMatchRepository, TournamentRegistrationRepository,
};
use crate::services::demo::DemoWithPlayers;
use crate::services::demo_sides::{DemoSideResolver, demo_side_player};
use crate::services::player_match_record::{MatchRecordReconciler, reconcile_best_effort};

/// Service for declaring and reading match lineups.
pub struct LineupService<LR, MR, RR, MMR, SER> {
    lineup_repo: Arc<LR>,
    match_repo: Arc<MR>,
    registration_repo: Arc<RR>,
    member_repo: Arc<MMR>,
    side_resolver: DemoSideResolver<SER>,
    /// Reconciles a completed match's player records after its demo lineup
    /// changes (a lineup built or rebuilt after completion). `None`: no
    /// reconciliation (tests, tools).
    record_reconciler: Option<Arc<dyn MatchRecordReconciler>>,
}

impl<LR, MR, RR, MMR, SER> Clone for LineupService<LR, MR, RR, MMR, SER> {
    fn clone(&self) -> Self {
        Self {
            lineup_repo: Arc::clone(&self.lineup_repo),
            match_repo: Arc::clone(&self.match_repo),
            registration_repo: Arc::clone(&self.registration_repo),
            member_repo: Arc::clone(&self.member_repo),
            side_resolver: self.side_resolver.clone(),
            record_reconciler: self.record_reconciler.clone(),
        }
    }
}

impl<LR, MR, RR, MMR, SER> LineupService<LR, MR, RR, MMR, SER>
where
    LR: MatchLineupRepository,
    MR: TournamentMatchRepository,
    RR: TournamentRegistrationRepository,
    MMR: LeagueTeamMemberRepository,
    SER: DemoSideEvidenceRepository,
{
    /// Create a new lineup service.
    pub fn new(
        lineup_repo: Arc<LR>,
        match_repo: Arc<MR>,
        registration_repo: Arc<RR>,
        member_repo: Arc<MMR>,
        side_evidence_repo: Arc<SER>,
    ) -> Self {
        Self {
            lineup_repo,
            match_repo,
            registration_repo,
            member_repo,
            side_resolver: DemoSideResolver::new(side_evidence_repo),
            record_reconciler: None,
        }
    }

    /// Reconcile player records whenever a demo lineup changes.
    #[must_use]
    pub fn with_record_reconciler(mut self, reconciler: Arc<dyn MatchRecordReconciler>) -> Self {
        self.record_reconciler = Some(reconciler);
        self
    }

    /// Bring the match's player records in line with its changed lineup
    /// (a no-op for a match that is not completed). Best-effort.
    async fn reconcile_records(&self, match_id: TournamentMatchId) {
        reconcile_best_effort(self.record_reconciler.as_ref(), match_id).await;
    }

    /// Declare (create or replace) the provisional lineup for a registration.
    ///
    /// Validates that the registration is a participant in the match and that
    /// the match has not started (declaration closes at the `PickBan`/
    /// `InProgress` lock). `was_rostered` is snapshotted per player.
    pub async fn declare_lineup(
        &self,
        match_id: TournamentMatchId,
        registration_id: TournamentRegistrationId,
        player_ids: Vec<PlayerId>,
        declared_by: UserId,
        submit: bool,
        notes: Option<String>,
    ) -> Result<MatchLineupWithPlayers, DomainError> {
        let match_ = self
            .match_repo
            .find_by_id(match_id)
            .await?
            .ok_or(DomainError::TournamentMatchNotFound(match_id))?;

        // The registration must be one of the two participants.
        let is_participant = match_.participant1_registration_id == Some(registration_id)
            || match_.participant2_registration_id == Some(registration_id);
        if !is_participant {
            return Err(DomainError::NotAuthorized(
                "Registration is not a participant in this match".to_string(),
            ));
        }

        // Declaration window closes once the match starts. The lock is stamped
        // on the PickBan/InProgress transition; before that, editing is allowed.
        if !declaration_window_open(match_.status) {
            return Err(DomainError::InvalidState(format!(
                "Lineup cannot be declared while match is {}",
                match_.status
            )));
        }
        // Defence in depth: if a lineup already exists and is locked, refuse.
        if let Some(existing) = self
            .lineup_repo
            .find_by_match_registration(match_id, registration_id)
            .await?
            && !existing.is_editable()
        {
            return Err(DomainError::InvalidState(
                "Lineup is locked and can no longer be edited".to_string(),
            ));
        }

        // Resolve the roster snapshot for each declared player.
        let registration = self
            .registration_repo
            .find_by_id(registration_id)
            .await?
            .ok_or(DomainError::TournamentRegistrationNotFound(registration_id))?;

        let mut players = Vec::with_capacity(player_ids.len());
        for player_id in player_ids {
            let was_rostered = if let Some(team_season_id) = registration.team_season_id {
                self.member_repo
                    .is_member(team_season_id, player_id)
                    .await?
            } else {
                // Individual/adhoc registration: the "roster" is the registered player.
                registration.player_id == Some(player_id)
            };
            players.push(LineupPlayerInput {
                player_id,
                was_rostered,
                game_number: None,
                participation_status: ParticipationStatus::Confirmed,
            });
        }

        // Short-handed is advisory here; the min-size rule lives on the season
        // and is enforced at check-in gating (not built in this phase). We flag
        // an empty lineup as an obvious signal.
        let short_handed = players.is_empty();

        let cmd = DeclareLineupCommand {
            match_id,
            registration_id,
            players,
            declared_by,
            submit,
            short_handed,
            notes,
        };
        let lineup = self.lineup_repo.declare(cmd).await?;

        info!(
            match_id = %match_id,
            registration_id = %registration_id,
            declared_by = %declared_by,
            submit,
            "Provisional lineup declared"
        );

        self.lineup_repo
            .get_with_players(lineup.id)
            .await?
            .ok_or_else(|| DomainError::Internal("Lineup vanished after declare".to_string()))
    }

    /// Materialize the authoritative, demo-derived lineup for one registration
    /// and map (Phase C, the P-25 fix).
    ///
    /// `player_ids` are the demo's players that resolved to registered accounts
    /// AND played on this registration's side (the caller assigns the side from
    /// the demo's team structure). For each, `was_rostered` is snapshotted from
    /// the registration's roster; the repository auto-sets `is_substitute` when
    /// the player is not rostered (a registered non-rostered player is the
    /// ordinary casual-league substitute, §0b). Unregistered demo players are
    /// NOT materialized here — they are the ringer case raised through the
    /// result-review flow (Phase D).
    ///
    /// The demo is authoritative, so this runs regardless of whether a
    /// provisional lineup was declared — the system is correct even if nobody
    /// declared (§0b).
    pub async fn materialize_demo_lineup(
        &self,
        match_id: TournamentMatchId,
        registration_id: TournamentRegistrationId,
        game_number: Option<i32>,
        player_ids: Vec<PlayerId>,
    ) -> Result<MatchLineup, DomainError> {
        let registration = self
            .registration_repo
            .find_by_id(registration_id)
            .await?
            .ok_or(DomainError::TournamentRegistrationNotFound(registration_id))?;

        let mut players = Vec::with_capacity(player_ids.len());
        for player_id in player_ids {
            let was_rostered = if let Some(team_season_id) = registration.team_season_id {
                self.member_repo
                    .is_member(team_season_id, player_id)
                    .await?
            } else {
                registration.player_id == Some(player_id)
            };
            players.push(LineupPlayerInput {
                player_id,
                was_rostered,
                game_number,
                participation_status: ParticipationStatus::Confirmed,
            });
        }

        let lineup = self
            .lineup_repo
            .materialize_demo(MaterializeDemoLineup {
                match_id,
                registration_id,
                game_number,
                players,
            })
            .await?;

        info!(
            match_id = %match_id,
            registration_id = %registration_id,
            game_number = ?game_number,
            "Materialized demo-derived lineup"
        );
        Ok(lineup)
    }

    /// List all lineups for a match with their player rows.
    pub async fn list_for_match(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Vec<MatchLineupWithPlayers>, DomainError> {
        self.lineup_repo.list_for_match(match_id).await
    }

    /// Fetch a single lineup (with players) for one registration.
    pub async fn get_for_registration(
        &self,
        match_id: TournamentMatchId,
        registration_id: TournamentRegistrationId,
    ) -> Result<Option<MatchLineupWithPlayers>, DomainError> {
        let Some(lineup) = self
            .lineup_repo
            .find_by_match_registration(match_id, registration_id)
            .await?
        else {
            return Ok(None);
        };
        self.lineup_repo.get_with_players(lineup.id).await
    }

    /// Lock every lineup for a match. Called when the match transitions to
    /// `PickBan`/`InProgress` (§0 Q2). Idempotent.
    pub async fn lock_lineups(&self, match_id: TournamentMatchId) -> Result<u64, DomainError> {
        let locked = self.lineup_repo.lock_for_match(match_id).await?;
        if locked > 0 {
            info!(match_id = %match_id, locked, "Locked match lineups");
        }
        Ok(locked)
    }
}

impl<LR, MR, RR, MMR, SER> LineupService<LR, MR, RR, MMR, SER>
where
    LR: MatchLineupRepository,
    MR: TournamentMatchRepository,
    RR: TournamentRegistrationRepository,
    MMR: LeagueTeamMemberRepository,
    SER: DemoSideEvidenceRepository,
{
    /// Place one demo's resolved players on the match's sides. A player the
    /// demo shows in no live round (warmup only) did not play the map, so
    /// gets no slot; unknown rounds (older stats JSON) keep them.
    fn place_demo_players(
        match_id: TournamentMatchId,
        game_number: Option<i32>,
        demo: &Demo,
        players: &[DemoPlayer],
        resolution: &DemoSideResolution,
    ) -> Vec<(RegistrationSide, LineupPlayerInput)> {
        if let Some(reason) = resolution.unresolved_reason() {
            warn!(
                match_id = %match_id,
                demo_id = %demo.id,
                game_number = ?game_number,
                reason,
                sides = %resolution.summary(),
                "Demo teams not mapped to sides; placing only players whose own evidence names one side"
            );
        }

        // Every resolved player of a demo team goes to that team's side,
        // rostered or not: the lineup records who played, for whom.
        let mut placed = Vec::new();
        for p in players.iter().filter(|p| !p.stats.played_no_rounds()) {
            let Some(player_id) = p.player_id else {
                continue;
            };
            let who = demo_side_player(p);
            let placement = resolution.place(&who);
            let Some(side) = placement.side() else {
                info!(
                    match_id = %match_id,
                    demo_id = %demo.id,
                    player_id = %player_id,
                    steam_id = %p.steam_id,
                    team = ?p.team_name,
                    "Demo player left out of the lineup: side unknown"
                );
                continue;
            };
            if matches!(placement, Placement::DemoTeam(_))
                && resolution.rostered_on(&who, side.other())
                && !resolution.rostered_on(&who, side)
            {
                // P-26 territory (playing against one's own roster). The
                // demo wins for the lineup; the validator raises the review
                // where the season enforces lineup rules.
                warn!(
                    match_id = %match_id,
                    demo_id = %demo.id,
                    player_id = %player_id,
                    played_for = side.number(),
                    rostered_for = side.other().number(),
                    "Demo shows a rostered player playing for the other side; following the demo"
                );
            }
            placed.push((
                side,
                LineupPlayerInput {
                    player_id,
                    was_rostered: resolution.rostered_on(&who, side),
                    game_number,
                    participation_status: ParticipationStatus::Confirmed,
                },
            ));
        }
        placed
    }
}

/// Rounds a demo recorded (its final score's sum; 0 when unparsed).
fn demo_rounds(demo: &Demo) -> i32 {
    demo.metadata
        .as_ref()
        .map_or(0, |m| m.team1_score.saturating_add(m.team2_score))
}

/// The side that won the demo's map, when its teams map to the sides.
fn demo_winner(demo: &Demo, resolution: &DemoSideResolution) -> Option<RegistrationSide> {
    let meta = demo.metadata.as_ref()?;
    let label = match meta.team1_score.cmp(&meta.team2_score) {
        std::cmp::Ordering::Greater => &meta.team1_name,
        std::cmp::Ordering::Less => &meta.team2_name,
        std::cmp::Ordering::Equal => return None,
    };
    resolution.side_for_label(label)
}

/// One demo of a map, resolved.
struct ResolvedDemo<'a> {
    demo: &'a DemoWithPlayers,
    resolution: DemoSideResolution,
    rules: Option<MapWinRules>,
}

/// Which of a map's demos make its lineup, in the order their placements
/// win (a player two demos put on different sides takes the first's side).
///
/// The demo standing for the map ([`choose_map_demo`]: completed, agreeing,
/// longest — the series reconciler's rule) comes first. Another demo's
/// players count only for rounds the standing demo did not record: a demo
/// from before a backup restore (it starts earlier than the restored demo)
/// counts; an attempt the standing demo replays from the same round or
/// earlier (a restart from round 1) does not. A demo whose rounds are not
/// known counts. With no standing demo (none completed, or the completed
/// ones disagree), every demo counts, longest first.
fn lineup_demos<'a>(resolved: &'a [ResolvedDemo<'a>]) -> Vec<&'a ResolvedDemo<'a>> {
    let mut by_length: Vec<&ResolvedDemo> = resolved.iter().collect();
    by_length.sort_by_key(|d| std::cmp::Reverse(demo_rounds(&d.demo.demo)));
    let rules = resolved.first().and_then(|d| d.rules);
    let chosen = rules.and_then(|rules| {
        let indexed: Vec<usize> = (0..resolved.len()).collect();
        match choose_map_demo(
            &indexed,
            &rules,
            |&i| {
                resolved[i]
                    .demo
                    .demo
                    .metadata
                    .as_ref()
                    .map_or((0, 0), |m| (m.team1_score, m.team2_score))
            },
            |&i| demo_winner(&resolved[i].demo.demo, &resolved[i].resolution),
        ) {
            MapDemoChoice::Chosen(i) => Some(i),
            _ => None,
        }
    });
    let Some(chosen) = chosen.map(|i| &resolved[i]) else {
        return by_length;
    };
    let chosen_first = demo_first_round(&chosen.demo.demo);
    let mut out = vec![chosen];
    for d in by_length {
        if std::ptr::eq(d, chosen) {
            continue;
        }
        let replayed = match (demo_first_round(&d.demo.demo), chosen_first) {
            (Some(own), Some(standing)) => own >= standing,
            _ => false,
        };
        if !replayed {
            out.push(d);
        }
    }
    out
}

impl<LR, MR, RR, MMR, SER> LineupService<LR, MR, RR, MMR, SER>
where
    LR: MatchLineupRepository,
    MR: TournamentMatchRepository,
    RR: TournamentRegistrationRepository,
    MMR: LeagueTeamMemberRepository,
    SER: DemoSideEvidenceRepository,
{
    /// The lineup rows one map would get from `demos` (see
    /// [`crate::services::demo::DemoLineupMaterializer::materialize_game`]),
    /// without writing them. `None` when the match lacks two participants.
    pub async fn plan_game(
        &self,
        match_id: TournamentMatchId,
        game_number: Option<i32>,
        demos: &[DemoWithPlayers],
    ) -> Result<Option<ReplaceDemoGameLineup>, DomainError> {
        let match_ = self
            .match_repo
            .find_by_id(match_id)
            .await?
            .ok_or(DomainError::TournamentMatchNotFound(match_id))?;
        let (Some(reg1), Some(reg2)) = (
            match_.participant1_registration_id,
            match_.participant2_registration_id,
        ) else {
            return Ok(None);
        };

        let mut resolved = Vec::new();
        for d in demos {
            if let Some((resolution, rules)) = self
                .side_resolver
                .resolve_with_rules(match_id, &d.demo, &d.players, game_number)
                .await?
            {
                resolved.push(ResolvedDemo {
                    demo: d,
                    resolution,
                    rules,
                });
            }
        }
        let used = lineup_demos(&resolved);
        if used.len() < resolved.len() {
            info!(match_id = %match_id, game_number = ?game_number,
                demos = resolved.len(), used = used.len(),
                "Map's lineup leaves out attempts the standing demo replayed");
        }

        let mut chosen: Vec<(RegistrationSide, LineupPlayerInput)> = Vec::new();
        for d in used {
            for (side, input) in Self::place_demo_players(
                match_id,
                game_number,
                &d.demo.demo,
                &d.demo.players,
                &d.resolution,
            ) {
                match chosen.iter().find(|(_, c)| c.player_id == input.player_id) {
                    None => chosen.push((side, input)),
                    Some((kept, _)) if *kept != side => {
                        warn!(
                            match_id = %match_id,
                            demo_id = %d.demo.demo.id,
                            game_number = ?game_number,
                            player_id = %input.player_id,
                            kept = kept.number(),
                            "Demos of one map put a player on different sides; keeping the standing demo's"
                        );
                    }
                    Some(_) => {}
                }
            }
        }

        let (mut side1, mut side2) = (Vec::new(), Vec::new());
        for (side, input) in chosen {
            match side {
                RegistrationSide::One => side1.push(input),
                RegistrationSide::Two => side2.push(input),
            }
        }
        Ok(Some(ReplaceDemoGameLineup {
            match_id,
            game_number,
            demo_ids: demos.iter().map(|d| d.demo.id).collect(),
            sides: vec![(reg1, side1), (reg2, side2)],
        }))
    }
}

#[async_trait::async_trait]
impl<LR, MR, RR, MMR, SER> crate::services::demo::DemoLineupMaterializer
    for LineupService<LR, MR, RR, MMR, SER>
where
    LR: MatchLineupRepository,
    MR: TournamentMatchRepository,
    RR: TournamentRegistrationRepository,
    MMR: LeagueTeamMemberRepository,
    SER: DemoSideEvidenceRepository,
{
    async fn materialize_game(
        &self,
        match_id: TournamentMatchId,
        game_number: Option<i32>,
        demos: &[DemoWithPlayers],
    ) -> Result<Option<usize>, DomainError> {
        // Runs for every season: the lineup records who actually played, which
        // the match page shows. Enforcing the §0.4 lineup rules on it stays
        // opt-in (`league_seasons.lineup_required`), checked by the demo
        // validator.
        let Some(plan) = self.plan_game(match_id, game_number, demos).await? else {
            return Ok(Some(0));
        };
        let placed: usize = plan.sides.iter().map(|(_, p)| p.len()).sum();
        if !self.lineup_repo.replace_demo_game(plan).await? {
            info!(match_id = %match_id, game_number = ?game_number,
                "Map's demo links changed while its lineup was built; reading them again");
            return Ok(None);
        }
        info!(
            match_id = %match_id,
            game_number = ?game_number,
            demos = demos.len(),
            placed,
            "Materialized demo-derived lineup"
        );
        self.reconcile_records(match_id).await;
        Ok(Some(placed))
    }

    async fn plan_game(
        &self,
        match_id: TournamentMatchId,
        game_number: Option<i32>,
        demos: &[DemoWithPlayers],
    ) -> Result<Option<ReplaceDemoGameLineup>, DomainError> {
        Self::plan_game(self, match_id, game_number, demos).await
    }

    async fn clear_demo_lineup_game(
        &self,
        match_id: TournamentMatchId,
        game_number: Option<i32>,
    ) -> Result<u64, DomainError> {
        let cleared = self
            .lineup_repo
            .clear_demo_game(match_id, game_number)
            .await?;
        if cleared > 0 {
            self.reconcile_records(match_id).await;
        }
        Ok(cleared)
    }

    async fn prune_demo_lineups(&self, match_id: TournamentMatchId) -> Result<u64, DomainError> {
        let pruned = self.lineup_repo.prune_demo_games(match_id).await?;
        if pruned > 0 {
            self.reconcile_records(match_id).await;
        }
        Ok(pruned)
    }
}

/// Whether a provisional lineup may be declared while the match is in `status`.
///
/// Open before the match starts; closed once veto/play begins (the lock point).
const fn declaration_window_open(status: TournamentMatchStatus) -> bool {
    matches!(
        status,
        TournamentMatchStatus::Pending
            | TournamentMatchStatus::Ready
            | TournamentMatchStatus::Scheduled
            | TournamentMatchStatus::CheckingIn
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declaration_window_open_before_start() {
        assert!(declaration_window_open(TournamentMatchStatus::CheckingIn));
        assert!(declaration_window_open(TournamentMatchStatus::Scheduled));
        assert!(!declaration_window_open(TournamentMatchStatus::PickBan));
        assert!(!declaration_window_open(TournamentMatchStatus::InProgress));
        assert!(!declaration_window_open(TournamentMatchStatus::Completed));
    }
}
