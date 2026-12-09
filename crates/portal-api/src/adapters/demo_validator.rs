//! Demo validator adapter for the match completion saga.
//!
//! Wraps the DemoService to implement the MatchDemoValidator trait.

use async_trait::async_trait;
use portal_core::DemoMatchLinkId;
use portal_core::types::{LineupSource, substitutes_are_minority};
use portal_core::{DomainError, ResultClaimId, TournamentMatchId, TournamentRegistrationId};
use portal_db::{
    PgDemoSideEvidenceRepository, PgLeagueTeamMemberRepository, PgMatchLineupRepository,
    PgServerReservationRepository, PgTournamentMatchRepository, PgTournamentRegistrationRepository,
    PgTournamentRepository,
};
use portal_domain::entities::demo::{DemoPlayer, ParsedDemoMetadata};
use portal_domain::entities::demo_sides::{DemoSideResolution, RegistrationSide};
use portal_domain::entities::demo_validation::{
    DemoValidationResult, TeamSide, UnrecognizedPlayer,
};
use portal_domain::entities::result_claim::ResultClaim;
use portal_domain::repositories::DemoMatchLinkWithData;
use portal_domain::repositories::game_server::ServerReservationRepository;
use portal_domain::repositories::league_team::LeagueTeamMemberRepository;
use portal_domain::repositories::match_lineup::MatchLineupRepository;
use portal_domain::repositories::tournament::{
    TournamentMatchRepository, TournamentRegistrationRepository, TournamentRepository,
};
use portal_domain::services::demo_sides::{DemoSideResolver, demo_side_player};
use portal_domain::services::tournament::{DemoValidationOutcome, MatchDemoValidator};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tracing::{debug, warn};

use crate::series_recovery::{MapDemoChoice, MapWinRules, choose_map_demo};

use crate::state::AppDemoService;
use crate::state::AppEligibilityService;
use crate::state::AppResultService;

/// Adapter that wraps DemoService + ResultService to implement MatchDemoValidator.
#[derive(Clone)]
pub struct DemoValidatorAdapter {
    demo_service: AppDemoService,
    result_service: AppResultService,
    /// Phase D enforcement of the §0.4 lineup rules on the demo-derived lineup.
    enforcer: LineupEnforcer,
    /// Maps each demo's teams to the match's sides (shared with the lineup
    /// materializer).
    side_resolver: DemoSideResolver<PgDemoSideEvidenceRepository>,
    /// The match's reservation config carries the round rules that tell a
    /// completed map's demo from a partial one.
    reservation_repo: Arc<PgServerReservationRepository>,
}

impl DemoValidatorAdapter {
    /// Create a new adapter.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        demo_service: AppDemoService,
        result_service: AppResultService,
        lineup_repo: Arc<PgMatchLineupRepository>,
        match_repo: Arc<PgTournamentMatchRepository>,
        tournament_repo: Arc<PgTournamentRepository>,
        registration_repo: Arc<PgTournamentRegistrationRepository>,
        member_repo: Arc<PgLeagueTeamMemberRepository>,
        side_evidence_repo: Arc<PgDemoSideEvidenceRepository>,
        reservation_repo: Arc<PgServerReservationRepository>,
        eligibility_service: AppEligibilityService,
    ) -> Self {
        Self {
            demo_service,
            result_service,
            enforcer: LineupEnforcer::new(
                lineup_repo,
                match_repo,
                tournament_repo,
                registration_repo,
                member_repo,
                eligibility_service,
            ),
            side_resolver: DemoSideResolver::new(side_evidence_repo),
            reservation_repo,
        }
    }
}

/// Enforces the §0.4 lineup rules on the authoritative demo-derived lineup.
///
/// Covers the majority rule and the elo/eligibility caps. Extracted from the
/// adapter so it can be exercised without constructing the demo/result services.
#[derive(Clone)]
pub struct LineupEnforcer {
    lineup_repo: Arc<PgMatchLineupRepository>,
    match_repo: Arc<PgTournamentMatchRepository>,
    tournament_repo: Arc<PgTournamentRepository>,
    registration_repo: Arc<PgTournamentRegistrationRepository>,
    member_repo: Arc<PgLeagueTeamMemberRepository>,
    eligibility_service: AppEligibilityService,
}

impl LineupEnforcer {
    /// Create a new enforcer.
    pub fn new(
        lineup_repo: Arc<PgMatchLineupRepository>,
        match_repo: Arc<PgTournamentMatchRepository>,
        tournament_repo: Arc<PgTournamentRepository>,
        registration_repo: Arc<PgTournamentRegistrationRepository>,
        member_repo: Arc<PgLeagueTeamMemberRepository>,
        eligibility_service: AppEligibilityService,
    ) -> Self {
        Self {
            lineup_repo,
            match_repo,
            tournament_repo,
            registration_repo,
            member_repo,
            eligibility_service,
        }
    }

    /// Whether the §0.4 lineup rules are enforced for this match: only when
    /// its season opted in (`league_seasons.lineup_required`). Demo lineups
    /// are built for every season (they show who played), so the checks
    /// below must not be run on a season that did not opt in.
    pub async fn enforced_for_match(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<bool, DomainError> {
        self.lineup_repo
            .is_lineup_required_for_match(match_id)
            .await
    }

    /// Registered demo players whose side could not be inferred (§0b
    /// correction): resolved to an account but present in neither side's
    /// demo-derived lineup. They KEEP attribution — this only flags the
    /// ambiguous side for an admin to resolve via the review.
    ///
    /// With no demo-source lineup for the match, nothing is flagged. Callers
    /// check [`Self::enforced_for_match`] first.
    pub async fn sideless_registered(
        &self,
        match_id: TournamentMatchId,
        demo_players: &[DemoPlayer],
    ) -> Result<Vec<UnrecognizedPlayer>, DomainError> {
        let lineup_players = self
            .lineup_repo
            .list_players_by_source(match_id, LineupSource::Demo)
            .await?;
        if lineup_players.is_empty() {
            return Ok(Vec::new());
        }
        let in_lineup: std::collections::HashSet<_> =
            lineup_players.iter().map(|p| p.player_id).collect();

        Ok(demo_players
            .iter()
            .filter(|p| {
                p.player_id
                    .is_some_and(|pid| !in_lineup.contains(&pid))
            })
            .map(|p| UnrecognizedPlayer {
                steam_id: p.steam_id.clone(),
                player_name: format!(
                    "SIDE UNASSIGNED: registered player '{}' could not be assigned to a side — admin must resolve (attribution kept)",
                    p.player_name
                ),
                // The side is precisely what is unknown; the admin resolves it.
                team_side: TeamSide::Unknown,
                registration_side: 0,
            })
            .collect())
    }

    /// Enforce the §0.4 lineup rules on the authoritative (demo-derived) lineup:
    /// the majority rule (`substitutes_are_minority`) and the elo/eligibility
    /// caps (via `EligibilityService`). A violation is surfaced as an
    /// [`UnrecognizedPlayer`] so it RAISES the existing two-captain
    /// `roster_mismatch` review — it does NOT auto-void.
    ///
    /// With no demo-source lineup there are no players to check and nothing is
    /// raised. Callers check [`Self::enforced_for_match`] first.
    pub async fn lineup_violations(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Vec<UnrecognizedPlayer>, DomainError> {
        let Some(match_) = self.match_repo.find_by_id(match_id).await? else {
            return Ok(Vec::new());
        };
        let Some(tournament) = self
            .tournament_repo
            .find_by_id(match_.tournament_id)
            .await?
        else {
            return Ok(Vec::new());
        };
        let game_id = tournament.game_id;
        let settings = tournament.settings;

        // Resolve each side's team-season for the P-26 check (None for
        // individual/adhoc registrations — no roster to face).
        let mut team_seasons = [None, None];
        for (i, reg) in [
            match_.participant1_registration_id,
            match_.participant2_registration_id,
        ]
        .iter()
        .enumerate()
        {
            if let Some(reg) = reg {
                team_seasons[i] = self
                    .registration_repo
                    .find_by_id(*reg)
                    .await?
                    .and_then(|r| r.team_season_id);
            }
        }

        let mut violations = Vec::new();
        for (side, reg, opposing_ts) in [
            (1_i32, match_.participant1_registration_id, team_seasons[1]),
            (2_i32, match_.participant2_registration_id, team_seasons[0]),
        ] {
            let Some(reg) = reg else { continue };
            self.check_registration_lineup(
                match_id,
                reg,
                side,
                game_id,
                &settings,
                opposing_ts,
                &mut violations,
            )
            .await?;
        }
        Ok(violations)
    }

    #[allow(clippy::too_many_arguments)]
    async fn check_registration_lineup(
        &self,
        match_id: TournamentMatchId,
        registration_id: TournamentRegistrationId,
        side: i32,
        game_id: portal_core::GameId,
        settings: &serde_json::Value,
        opposing_team_season: Option<portal_core::LeagueTeamSeasonId>,
        out: &mut Vec<UnrecognizedPlayer>,
    ) -> Result<(), DomainError> {
        let Some(lineup) = self
            .lineup_repo
            .find_by_match_registration(match_id, registration_id)
            .await?
        else {
            return Ok(());
        };
        let Some(with_players) = self.lineup_repo.get_with_players(lineup.id).await? else {
            return Ok(());
        };

        // Consider the authoritative demo rows, de-duplicated per player (a
        // player appearing across maps counts once for the per-lineup rule).
        let mut seen = std::collections::HashSet::new();
        let mut player_ids = Vec::new();
        let mut sub_count = 0usize;
        for p in with_players
            .players
            .iter()
            .filter(|p| p.source == LineupSource::Demo)
        {
            if seen.insert(p.player_id) {
                player_ids.push(p.player_id);
                if p.is_substitute {
                    sub_count += 1;
                }
            }
        }
        if player_ids.is_empty() {
            return Ok(());
        }

        let team_side = if side == 2 {
            TeamSide::Team2
        } else {
            TeamSide::Team1
        };

        // Majority rule (§0.4): substitutes must be a strict minority.
        if !substitutes_are_minority(sub_count, player_ids.len()) {
            out.push(UnrecognizedPlayer {
                steam_id: String::new(),
                player_name: format!(
                    "LINEUP RULE: substitutes are not a minority ({sub_count} of {} played)",
                    player_ids.len()
                ),
                team_side,
                registration_side: side,
            });
        }

        // Elo / eligibility caps (§5a) on who actually played. Team CAPS
        // apply to the lineup — a lineup over a maximum is over it however
        // few played — but team MINIMUMS do not: this is a subset of the
        // roster (starters, no bench), so a roster that legitimately cleared
        // a floor at registration would be flagged for fielding five of its
        // seven players. Minimums bind at the commitment points instead
        // (registration), per EligibilityRestrictions::without_team_minimums.
        let restrictions =
            portal_domain::entities::eligibility::EligibilityRestrictions::from_settings(settings)
                .without_team_minimums();
        let elo_violations = self
            .eligibility_service
            .check_team(&restrictions, game_id, &player_ids)
            .await?;
        for v in elo_violations {
            out.push(UnrecognizedPlayer {
                steam_id: String::new(),
                player_name: format!("LINEUP RULE ({}): {}", v.restriction, v.message),
                team_side,
                registration_side: side,
            });
        }

        // P-26 (§0.4 rule 4): a player may not play AGAINST a team they are
        // rostered on. Review-raiser only — attribution is never touched.
        if let Some(opposing_ts) = opposing_team_season {
            for pid in &player_ids {
                if self.member_repo.is_member(opposing_ts, *pid).await? {
                    out.push(UnrecognizedPlayer {
                        steam_id: String::new(),
                        player_name: format!(
                            "LINEUP RULE (P-26): player {pid} is rostered on the OPPOSING team and played against it"
                        ),
                        team_side,
                        registration_side: side,
                    });
                }
            }
        }
        Ok(())
    }
}

impl DemoValidatorAdapter {
    /// The claimed demo links of a map that has several claimed demos and
    /// are not the one standing for it ([`choose_map_demo`]): when the
    /// completed demos agree, every other demo of the map; when they
    /// disagree, the partial ones (the completed ones are all checked, so
    /// the disagreement reaches the review). A map with no completed demo
    /// keeps all of them.
    async fn superseded_demo_links(
        &self,
        match_id: TournamentMatchId,
        claim: &ResultClaim,
        demo_links: &[DemoMatchLinkWithData],
    ) -> HashSet<DemoMatchLinkId> {
        // Group the claimed, parsed demos by the map they stand for.
        let mut by_game: HashMap<i32, Vec<&DemoMatchLinkWithData>> = HashMap::new();
        for data in demo_links {
            if !claim.demo_link_ids.contains(&data.link.id) || data.demo.metadata.is_none() {
                continue;
            }
            let game = data.link.game_number.or_else(|| {
                claim
                    .game_results
                    .iter()
                    .find(|gr| gr.demo_link_id == Some(data.link.id))
                    .map(|gr| gr.game_number)
            });
            if let Some(game) = game {
                by_game.entry(game).or_default().push(data);
            }
        }
        let mut superseded = HashSet::new();
        if by_game.values().all(|demos| demos.len() < 2) {
            return superseded;
        }
        let rules = match self.reservation_repo.find_latest_by_match(match_id).await {
            Ok(reservation) => MapWinRules::from_cvars(
                reservation
                    .as_ref()
                    .and_then(|r| r.match_config.as_ref())
                    .and_then(|config| config.get("cvars")),
            ),
            Err(e) => {
                warn!(match_id = %match_id, error = %e,
                    "Demo validation: reservation unavailable; using the default round rules");
                Some(MapWinRules::default())
            }
        };
        let Some(rules) = rules else {
            // Round rules not understood: a finished map cannot be told from
            // a partial one, so every demo is checked.
            return superseded;
        };
        for (game, demos) in by_game {
            if demos.len() < 2 {
                continue;
            }
            // Each demo's score and winning side (when its teams map to the
            // participants).
            let mut scored: Vec<(DemoMatchLinkId, (i32, i32), Option<RegistrationSide>)> =
                Vec::new();
            for data in &demos {
                let Some(meta) = data.demo.metadata.as_ref() else {
                    continue;
                };
                let sides = self
                    .side_resolver
                    .resolve(match_id, &data.demo, &data.players, Some(game))
                    .await
                    .ok()
                    .flatten();
                let winner =
                    oriented_demo_score(meta, sides.as_ref()).and_then(|(p1, p2)| {
                        match p1.cmp(&p2) {
                            std::cmp::Ordering::Greater => Some(RegistrationSide::One),
                            std::cmp::Ordering::Less => Some(RegistrationSide::Two),
                            std::cmp::Ordering::Equal => None,
                        }
                    });
                scored.push((data.link.id, (meta.team1_score, meta.team2_score), winner));
            }
            let keep: Vec<DemoMatchLinkId> =
                match choose_map_demo(&scored, &rules, |d| d.1, |d| d.2) {
                    MapDemoChoice::Chosen(chosen) => vec![chosen.0],
                    MapDemoChoice::Conflicting(completed) => {
                        completed.iter().map(|d| d.0).collect()
                    }
                    MapDemoChoice::NoneCompleted => continue,
                };
            for (id, ..) in &scored {
                if !keep.contains(id) {
                    superseded.insert(*id);
                }
            }
            debug!(match_id = %match_id, game, demos = demos.len(), kept = keep.len(),
                "Demo validation: map has several demos; checking the one standing for it");
        }
        superseded
    }
}

#[async_trait]
impl MatchDemoValidator for DemoValidatorAdapter {
    async fn validate_match_demos(
        &self,
        match_id: TournamentMatchId,
        claim_id: ResultClaimId,
    ) -> Result<Vec<DemoValidationOutcome>, DomainError> {
        // Get the confirmed claim for game results
        let claim = self.result_service.get_claim_by_id(claim_id).await?;

        debug!(
            claim_id = %claim_id,
            demo_link_ids = ?claim.demo_link_ids,
            game_results_count = claim.game_results.len(),
            "Validating demos for claim"
        );

        // Skip if no demos linked
        if claim.demo_link_ids.is_empty() {
            debug!("No demo_link_ids in claim, skipping validation");
            return Ok(Vec::new());
        }

        // Get demos linked to the match with full data
        let demo_links = self
            .demo_service
            .get_match_demos_with_data(match_id, true, None)
            .await?;

        debug!(
            match_id = %match_id,
            demo_links_count = demo_links.len(),
            "Found demo links for match"
        );

        if demo_links.is_empty() {
            debug!("No demo links found for match, skipping validation");
            return Ok(Vec::new());
        }

        // The lineup rules apply only on a season that opted in; demo lineups
        // exist for every season (they show who played).
        let enforce_lineups = self.enforcer.enforced_for_match(match_id).await?;

        let mut outcomes = Vec::new();

        // A map can have several demos (an aborted attempt and the replay,
        // a partial demo from before a restore and the full one). Only the
        // one standing for the map is checked against the claim, by the
        // series reconciler's rule; the others say nothing about the result.
        let superseded = self
            .superseded_demo_links(match_id, &claim, &demo_links)
            .await;

        for link_data in &demo_links {
            let link = &link_data.link;

            // Only validate links that are in the claim's demo_link_ids
            if !claim.demo_link_ids.contains(&link.id) || superseded.contains(&link.id) {
                continue;
            }

            // Find the corresponding game result for this link.
            //
            // Prefer the link's own `game_number`, but fall back to the game result
            // that points at THIS link. The auto-linker creates links with
            // `game_number: None` (services/demo.rs:498), so before the fallback every
            // auto-linked demo fell through to the series-level score below and was
            // compared against the demo's per-MAP score: a correct BO1 claim of 1-0
            // (16-14 on the map) was checked against 13-7 and always "mismatched".
            // That raised a spurious review, which pauses the completion saga
            // (match_completion.rs:409) and stops the winner advancing until an admin
            // approves. `GameResult.demo_link_id` carried the mapping all along.
            let game_result = link
                .game_number
                .and_then(|gn| claim.game_results.iter().find(|gr| gr.game_number == gn))
                .or_else(|| {
                    claim
                        .game_results
                        .iter()
                        .find(|gr| gr.demo_link_id == Some(link.id))
                });

            // Build validation result
            let mut validation = DemoValidationResult::default();

            // P-23 revival (Phase D): a demo player who did NOT resolve to a
            // registered account is a "ringer" (§0.4 rule 1 — an outsider has no
            // account). Diff the demo's players against recognised accounts:
            // `player_id == None` after resolution means "no account on the
            // site". These become `unrecognized_players`, which raises the
            // existing two-captain `roster_mismatch` review rather than being
            // silently attributed.
            let demo = &link_data.demo;
            // Which participant each of the demo's teams is, from player
            // evidence (never from the demo's label order).
            // A failure to load the evidence must not fail the completion
            // saga's validation step: it degrades to "sides unknown" (ringers
            // unsided, the score checked in either order).
            let sides = match self
                .side_resolver
                .resolve(match_id, demo, &link_data.players, link.game_number)
                .await
            {
                Ok(sides) => sides,
                Err(e) => {
                    warn!(match_id = %match_id, demo_id = %demo.id, error = %e,
                        "Demo validation: side evidence unavailable; treating the demo's sides as unknown");
                    None
                }
            };
            if let Some(reason) = sides
                .as_ref()
                .and_then(DemoSideResolution::unresolved_reason)
            {
                warn!(match_id = %match_id, demo_id = %demo.id, reason,
                    "Demo validation: demo teams not mapped to participants");
            }
            let mut unrecognized = unrecognized_from_players(&link_data.players, sides.as_ref());

            // §0b correction: a registered player whose side could not be
            // inferred (in neither side's demo lineup) keeps attribution but is
            // flagged here so an admin resolves the side via the review.
            if enforce_lineups {
                unrecognized.extend(
                    self.enforcer
                        .sideless_registered(match_id, &link_data.players)
                        .await?,
                );
            }
            if let Some(ref metadata) = demo.metadata {
                // Extract claimed score for this game
                let claimed_score = game_result.map_or(
                    (
                        claim.claimed_participant1_score,
                        claim.claimed_participant2_score,
                    ),
                    |gr| (gr.participant1_score, gr.participant2_score),
                );
                validation.claimed_score = claimed_score;

                // Check scores
                let extracted_score = (metadata.team1_score, metadata.team2_score);
                validation.extracted_score = Some(extracted_score);

                match oriented_demo_score(metadata, sides.as_ref()) {
                    // The demo's teams are known: the score must agree as
                    // participant 1 - participant 2, so a claim with the
                    // winner reversed is caught.
                    Some(oriented) if oriented == claimed_score => {
                        validation.extracted_score = Some(oriented);
                        validation.is_valid = true;
                        validation.confidence = 0.95;
                    }
                    Some(oriented) => {
                        validation.extracted_score = Some(oriented);
                        validation.add_error(format!(
                            "Score mismatch: demo shows {}-{} (participant 1-participant 2) but claim says {}-{}",
                            oriented.0, oriented.1, claimed_score.0, claimed_score.1,
                        ));
                    }
                    None => {
                        if let Some(confidence) =
                            demo_score_agreement(extracted_score, claimed_score)
                        {
                            validation.is_valid = true;
                            validation.confidence = confidence;
                        } else {
                            validation.add_error(format!(
                                "Score mismatch: demo shows {}-{} but claim says {}-{}",
                                extracted_score.0,
                                extracted_score.1,
                                claimed_score.0,
                                claimed_score.1,
                            ));
                        }
                    }
                }

                // Check map name (if game result has map info)
                if let Some(gr) = game_result {
                    if metadata.map_name.to_lowercase() == gr.map_id.to_lowercase() {
                        validation.map_match = true;
                    } else {
                        validation.map_match = false;
                        validation.add_warning(
                            format!(
                                "Map mismatch: demo map '{}' vs claimed '{}'",
                                metadata.map_name, gr.map_id
                            ),
                            0.3,
                        );
                    }
                }
            } else {
                // No metadata — can't validate
                validation.add_warning("Demo has no parsed metadata".to_string(), 0.5);
                validation.claimed_score = (
                    claim.claimed_participant1_score,
                    claim.claimed_participant2_score,
                );
            }

            // Include outcomes with score/map issues OR an unrecognized (ringer)
            // player — the latter must raise the roster-mismatch review even when
            // the score matches perfectly.
            if !validation.errors.is_empty()
                || !validation.warnings.is_empty()
                || !unrecognized.is_empty()
            {
                outcomes.push(DemoValidationOutcome {
                    link_id: link.id,
                    validation,
                    unrecognized_players: unrecognized,
                });
            }
        }

        // Phase D enforcement: check the §0.4 lineup rules (majority + elo caps)
        // on the authoritative demo-derived lineup. Violations RAISE the review
        // (never auto-void). Attach to an existing outcome if any, else create a
        // synthetic one anchored to the first demo link so the review can fire.
        let lineup_violations = if enforce_lineups {
            self.enforcer.lineup_violations(match_id).await?
        } else {
            Vec::new()
        };
        if !lineup_violations.is_empty() {
            if let Some(first) = outcomes.first_mut() {
                first.unrecognized_players.extend(lineup_violations);
            } else if let Some(link) = demo_links.first() {
                outcomes.push(DemoValidationOutcome {
                    link_id: link.link.id,
                    validation: DemoValidationResult::default(),
                    unrecognized_players: lineup_violations,
                });
            }
        }

        Ok(outcomes)
    }
}

/// Diff a demo's players against recognised (registered) accounts.
///
/// A `DemoPlayer` whose `player_id` is `None` did not resolve to any
/// `players.steam_id_64` — i.e. it has no site account. Under §0.4 rule 1 that
/// is the ringer case: an outsider has no account. Each such player becomes an
/// [`UnrecognizedPlayer`], which the review flow turns into a `roster_mismatch`.
///
/// The side comes from the shared demo-side resolution: the player's demo
/// team when the demo's teams were mapped to the participants, else their own
/// evidence (a Steam ID the match config listed). With neither, the side is
/// [`TeamSide::Unknown`] — never guessed from the demo's label order. The
/// review is raised either way.
fn unrecognized_from_players(
    players: &[DemoPlayer],
    sides: Option<&DemoSideResolution>,
) -> Vec<UnrecognizedPlayer> {
    players
        .iter()
        .filter(|p| p.player_id.is_none())
        .map(|p| {
            let side = sides.and_then(|r| r.place(&demo_side_player(p)).side());
            let (team_side, registration_side) = match side {
                Some(RegistrationSide::One) => (TeamSide::Team1, 1),
                Some(RegistrationSide::Two) => (TeamSide::Team2, 2),
                None => (TeamSide::Unknown, 0),
            };
            UnrecognizedPlayer {
                steam_id: p.steam_id.clone(),
                player_name: p.player_name.clone(),
                team_side,
                registration_side,
            }
        })
        .collect()
}

/// The demo's map score as (participant 1, participant 2), when the demo's
/// teams are mapped to the participants. The metadata's `team1_score`
/// belongs to its `team1_name` label, whatever that label's side.
fn oriented_demo_score(
    metadata: &ParsedDemoMetadata,
    sides: Option<&DemoSideResolution>,
) -> Option<(i32, i32)> {
    let sides = sides?;
    let first = sides.side_for_label(&metadata.team1_name)?;
    let second = sides.side_for_label(&metadata.team2_name)?;
    match (first, second) {
        (RegistrationSide::One, RegistrationSide::Two) => {
            Some((metadata.team1_score, metadata.team2_score))
        }
        (RegistrationSide::Two, RegistrationSide::One) => {
            Some((metadata.team2_score, metadata.team1_score))
        }
        _ => None,
    }
}

/// Whether a demo's map score agrees with the claimed one, and how surely.
///
/// Used only when the demo's teams could not be mapped to the participants
/// (see [`oriented_demo_score`]): the demo's team 1 is an arbitrary label
/// (demo-stats names the group that started on CT `team_1`), so the claimed
/// score is then accepted in either orientation. Comparing positionally only flagged correct results whose
/// demo listed the teams the other way round as a score mismatch, which
/// paused the completion and held up the standings until an admin approved.
fn demo_score_agreement(demo: (i32, i32), claimed: (i32, i32)) -> Option<f32> {
    if demo == claimed {
        Some(0.9)
    } else if (demo.1, demo.0) == claimed {
        Some(0.8)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use portal_core::{DemoId, DemoPlayerId, PlayerId};
    use portal_domain::entities::demo::DemoPlayerStats;
    use portal_domain::entities::demo_sides::{
        EvidenceKey, SideEvidence, SideEvidenceSource, resolve_demo_team_sides,
    };

    #[test]
    fn a_demo_score_matches_in_either_team_order() {
        assert_eq!(demo_score_agreement((13, 7), (13, 7)), Some(0.9));
        assert_eq!(demo_score_agreement((7, 13), (13, 7)), Some(0.8));
        assert_eq!(demo_score_agreement((13, 9), (13, 7)), None);
    }

    fn demo_player(steam_id: &str, team: &str, player_id: Option<PlayerId>) -> DemoPlayer {
        DemoPlayer {
            id: DemoPlayerId::new(),
            demo_id: DemoId::new(),
            steam_id: steam_id.to_string(),
            player_name: format!("name_{steam_id}"),
            team_name: Some(team.to_string()),
            player_id,
            stats: DemoPlayerStats::default(),
            created_at: chrono::Utc::now(),
        }
    }

    fn config_evidence(steam: &str, side: RegistrationSide) -> SideEvidence {
        SideEvidence {
            key: EvidenceKey::Steam(steam.to_string()),
            side,
            source: SideEvidenceSource::MatchConfig,
        }
    }

    fn resolution(players: &[DemoPlayer], evidence: &[SideEvidence]) -> DemoSideResolution {
        let view: Vec<_> = players.iter().map(demo_side_player).collect();
        resolve_demo_team_sides(&view, evidence)
    }

    /// The demo lists participant 2's team first ("Alpha" is side 2): the
    /// ringers' sides follow the players, not the label order.
    #[test]
    fn ringers_take_the_side_of_their_demo_team() {
        let players = vec![
            // Registered (has an account) -> recognised, not a ringer.
            demo_player("111", "Alpha", Some(PlayerId::new())),
            demo_player("112", "Alpha", Some(PlayerId::new())),
            demo_player("444", "Bravo", Some(PlayerId::new())),
            demo_player("445", "Bravo", Some(PlayerId::new())),
            // Unregistered on Alpha -> ringer, side 2.
            demo_player("222", "Alpha", None),
            // Unregistered on Bravo -> ringer, side 1.
            demo_player("333", "Bravo", None),
        ];
        let sides = resolution(
            &players,
            &[
                config_evidence("111", RegistrationSide::Two),
                config_evidence("112", RegistrationSide::Two),
                config_evidence("444", RegistrationSide::One),
                config_evidence("445", RegistrationSide::One),
            ],
        );
        assert!(sides.is_resolved(), "{}", sides.summary());

        let out = unrecognized_from_players(&players, Some(&sides));
        assert_eq!(out.len(), 2, "only the two accountless players are ringers");
        let s2 = out.iter().find(|u| u.steam_id == "222").unwrap();
        assert_eq!((s2.team_side, s2.registration_side), (TeamSide::Team2, 2));
        let s3 = out.iter().find(|u| u.steam_id == "333").unwrap();
        assert_eq!((s3.team_side, s3.registration_side), (TeamSide::Team1, 1));
    }

    #[test]
    fn a_ringer_whose_side_is_unknown_is_not_put_on_team_1() {
        let players = vec![
            demo_player("111", "Alpha", Some(PlayerId::new())),
            demo_player("222", "Alpha", None),
        ];
        for sides in [None, Some(resolution(&players, &[]))] {
            let out = unrecognized_from_players(&players, sides.as_ref());
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].team_side, TeamSide::Unknown);
            assert_eq!(out[0].registration_side, 0);
        }
    }

    #[test]
    fn all_recognised_players_yield_no_ringers() {
        let players = vec![
            demo_player("1", "Alpha", Some(PlayerId::new())),
            demo_player("2", "Bravo", Some(PlayerId::new())),
        ];
        assert!(unrecognized_from_players(&players, None).is_empty());
    }

    #[test]
    fn the_demo_score_is_oriented_by_the_resolved_sides() {
        let players = vec![
            demo_player("1", "team_1", None),
            demo_player("3", "team_1", None),
            demo_player("2", "team_2", None),
            demo_player("4", "team_2", None),
        ];
        let meta = ParsedDemoMetadata {
            map_name: "de_dust2".into(),
            match_date: None,
            team1_name: "team_1".into(),
            team2_name: "team_2".into(),
            team1_score: 13,
            team2_score: 7,
            total_rounds: 20,
            duration_seconds: None,
        };
        // team_1 is participant 2: participant 1 scored 7.
        let sides = resolution(
            &players,
            &[
                config_evidence("1", RegistrationSide::Two),
                config_evidence("3", RegistrationSide::Two),
                config_evidence("2", RegistrationSide::One),
                config_evidence("4", RegistrationSide::One),
            ],
        );
        assert_eq!(oriented_demo_score(&meta, Some(&sides)), Some((7, 13)));
        // Unknown sides: no orientation (the either-order check applies).
        assert_eq!(
            oriented_demo_score(&meta, Some(&resolution(&players, &[]))),
            None
        );
        assert_eq!(oriented_demo_score(&meta, None), None);
    }
}
