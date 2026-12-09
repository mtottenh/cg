//! Match completion saga.
//!
//! Orchestrates the multi-step process of completing a match:
//! 1. Validate the match result
//! 2. Validate demos (if any linked) and create review if needed
//! 3. Get bracket info
//! 4. Complete match status
//! 5. Advance winner to next match
//! 6. Route loser (to losers bracket or eliminate)
//! 7. Update standings (for round robin/swiss formats)

use std::sync::Arc;

use async_trait::async_trait;
use portal_core::types::{BracketType, TournamentMatchStatus};
use portal_core::{
    DomainError, ResultClaimId, ResultReviewId, SagaId, TournamentBracketId, TournamentMatchId,
    TournamentRegistrationId, TournamentStageId,
};
use serde::{Deserialize, Serialize};
use tracing::{info, instrument, warn};

use crate::entities::demo_validation::{DemoValidationResult, UnrecognizedPlayer};
use crate::entities::result_review::{ResultReview, ResultReviewStatus};
use crate::entities::saga::{SagaContext, SagaExecution};
use crate::entities::tournament::{TournamentBracket, TournamentMatch};
use crate::repositories::evidence::{
    CreateProgressionLog, ProgressionLogRepository, ProgressionType, SagaExecutionRepository,
};
use crate::repositories::tournament::{
    ParticipantSlot, TournamentBracketRepository, TournamentMatchRepository,
    TournamentRegistrationRepository, TournamentStandingsRepository,
};
use crate::services::tournament::{Saga, SagaCoordinator, SagaDefinition, SagaResult};
use portal_core::types::MatchParticipantSource;

// =============================================================================
// DEMO VALIDATION & REVIEW TRAITS
// =============================================================================

/// Outcome of validating a single demo-match link.
#[derive(Debug, Clone)]
pub struct DemoValidationOutcome {
    /// The demo match link ID that was validated.
    pub link_id: portal_core::DemoMatchLinkId,
    /// The validation result.
    pub validation: DemoValidationResult,
    /// Unrecognized players found in the demo.
    pub unrecognized_players: Vec<UnrecognizedPlayer>,
}

/// Trait for validating demos linked to a match.
///
/// Used by the saga to validate demo evidence without depending on the full DemoService.
#[async_trait]
pub trait MatchDemoValidator: Send + Sync + 'static {
    /// Validate all demos linked to a match against the confirmed result.
    ///
    /// Returns only outcomes with issues (non-empty warnings/errors).
    async fn validate_match_demos(
        &self,
        match_id: TournamentMatchId,
        claim_id: ResultClaimId,
    ) -> Result<Vec<DemoValidationOutcome>, DomainError>;
}

/// Trait for creating result reviews from validation outcomes.
///
/// Used by the saga to create reviews without depending on the full ResultReviewService.
#[async_trait]
pub trait ReviewCreator: Send + Sync + 'static {
    /// Create a result review if validation issues were found.
    ///
    /// Returns `None` if no review is needed.
    async fn create_if_needed(
        &self,
        result_claim_id: ResultClaimId,
        match_id: TournamentMatchId,
        outcomes: &[DemoValidationOutcome],
        captain1_reg_id: TournamentRegistrationId,
        captain2_reg_id: TournamentRegistrationId,
    ) -> Result<Option<ResultReview>, DomainError>;

    /// Get the review for a match (if one exists).
    async fn get_for_match(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Option<ResultReview>, DomainError>;
}

/// Trait for updating player stats after match completion.
///
/// Used by the saga to update player game profiles without depending on the full service stack.
#[async_trait]
pub trait MatchStatsUpdater: Send + Sync + 'static {
    /// Update player stats for all participants after a match completes.
    ///
    /// The implementation should look up the game_id from the match/tournament,
    /// resolve player IDs from registrations, and call the appropriate plugin
    /// and profile service methods.
    async fn update_player_stats(
        &self,
        match_id: TournamentMatchId,
        winner_registration_id: TournamentRegistrationId,
        loser_registration_id: TournamentRegistrationId,
        is_forfeit: bool,
    ) -> Result<(), DomainError>;

    /// Bring the match's player records (the profile win/loss ledger) in
    /// line with its current result and lineups. Called after anything that
    /// settles or changes a recorded result. Idempotent.
    async fn reconcile_match_records(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<(), DomainError> {
        let _ = match_id;
        Ok(())
    }
}

/// Trait for moving a multi-stage tournament on when a stage finishes.
///
/// Used by the saga so the last group result seeds the playoffs without
/// depending on the full `ProgressionService`.
#[async_trait]
pub trait StageAdvancer: Send + Sync + 'static {
    /// If `bracket_id` belongs to a group stage whose brackets have all
    /// finished, generate the next stage from the standings and open it.
    /// Returns the stage that was opened; `None` when there was nothing to
    /// do (bracket or stage unfinished, not a group stage, already advanced).
    async fn advance_if_stage_complete(
        &self,
        bracket_id: TournamentBracketId,
    ) -> Result<Option<TournamentStageId>, DomainError>;
}

/// What was done with a match found seating a departed participant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepartureOutcome {
    /// One side had left: the match was forfeited to the other.
    Walkover,
    /// Both sides had left: the match was called off with no winner.
    CalledOff,
}

/// Trait for forfeiting a match on behalf of a participant who has left the
/// tournament (withdrawn, disqualified, no-show).
///
/// Used by the saga when progression seats such a participant in a match
/// that then becomes playable, without depending on the forfeit service.
#[async_trait]
pub trait DepartedParticipantForfeiter: Send + Sync + 'static {
    /// If `match_id` is playable and one (or both) of its participants has
    /// left the tournament, record the forfeit (or double forfeit) and
    /// return what was done. `None` when the match is not playable yet, is
    /// already decided, or both participants are still in the event.
    ///
    /// Only records the result; settling it (advancing the walkover winner,
    /// standings, stage advancement) is the caller's job.
    async fn forfeit_if_departed(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Option<DepartureOutcome>, DomainError>;
}

// =============================================================================
// INPUT/OUTPUT TYPES
// =============================================================================

/// Input for match completion saga.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchCompletionInput {
    /// The match being completed.
    pub match_id: TournamentMatchId,
    /// The winner registration ID.
    pub winner_registration_id: TournamentRegistrationId,
    /// The loser registration ID.
    pub loser_registration_id: TournamentRegistrationId,
    /// Winner's score.
    pub winner_score: i32,
    /// Loser's score.
    pub loser_score: i32,
    /// Whether this was a forfeit.
    pub is_forfeit: bool,
    /// ID of the saga execution for tracking.
    pub saga_id: Option<SagaId>,
    /// The result claim ID (used for demo validation).
    pub result_claim_id: Option<ResultClaimId>,
}

/// Output of match completion saga.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchCompletionOutput {
    /// The completed match.
    pub match_id: TournamentMatchId,
    /// Next match ID for the winner (if any).
    pub winner_next_match_id: Option<TournamentMatchId>,
    /// Next match ID for the loser (if any - double elim only).
    pub loser_next_match_id: Option<TournamentMatchId>,
    /// Whether standings were updated.
    pub standings_updated: bool,
    /// Whether this result finished a group stage and seeded the next one.
    #[serde(default)]
    pub stage_advanced: bool,
    /// Whether a review is pending.
    pub review_pending: bool,
    /// The review ID if one was created.
    pub review_id: Option<ResultReviewId>,
    /// Summary message.
    pub summary: String,
}

/// What [`MatchCompletionSaga::settle_result`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SettleOutcome {
    /// The full completion saga ran (winner advancement, standings, stage).
    pub progression_ran: bool,
    /// The result finished a group stage and seeded the next one.
    pub stage_advanced: bool,
}

// =============================================================================
// MATCH COMPLETION SAGA
// =============================================================================

/// Saga for completing a match and processing bracket progression.
///
/// This saga handles:
/// - Match result validation
/// - Demo validation and review creation
/// - Match completion
/// - Winner advancement to next match
/// - Loser routing (elimination or losers bracket)
/// - Standings updates for round robin/swiss
pub struct MatchCompletionSaga<TMR, TBR, TRR, TSTR, SR, PLR, MDV, RC, MSU, SA> {
    match_repo: Arc<TMR>,
    bracket_repo: Arc<TBR>,
    registration_repo: Arc<TRR>,
    standings_repo: Arc<TSTR>,
    saga_repo: Arc<SR>,
    progression_log_repo: Arc<PLR>,
    demo_validator: Arc<MDV>,
    review_creator: Arc<RC>,
    stats_updater: Arc<MSU>,
    stage_advancer: Arc<SA>,
    /// Optional: without it, matches seating a departed participant are
    /// left for an admin (the pre-existing behaviour).
    departed_forfeiter: Option<Arc<dyn DepartedParticipantForfeiter>>,
}

impl<TMR, TBR, TRR, TSTR, SR, PLR, MDV, RC, MSU, SA> Clone
    for MatchCompletionSaga<TMR, TBR, TRR, TSTR, SR, PLR, MDV, RC, MSU, SA>
{
    fn clone(&self) -> Self {
        Self {
            match_repo: Arc::clone(&self.match_repo),
            bracket_repo: Arc::clone(&self.bracket_repo),
            registration_repo: Arc::clone(&self.registration_repo),
            standings_repo: Arc::clone(&self.standings_repo),
            saga_repo: Arc::clone(&self.saga_repo),
            progression_log_repo: Arc::clone(&self.progression_log_repo),
            demo_validator: Arc::clone(&self.demo_validator),
            review_creator: Arc::clone(&self.review_creator),
            stats_updater: Arc::clone(&self.stats_updater),
            stage_advancer: Arc::clone(&self.stage_advancer),
            departed_forfeiter: self.departed_forfeiter.clone(),
        }
    }
}

impl<TMR, TBR, TRR, TSTR, SR, PLR, MDV, RC, MSU, SA>
    MatchCompletionSaga<TMR, TBR, TRR, TSTR, SR, PLR, MDV, RC, MSU, SA>
where
    TMR: TournamentMatchRepository,
    TBR: TournamentBracketRepository,
    TRR: TournamentRegistrationRepository,
    TSTR: TournamentStandingsRepository,
    SR: SagaExecutionRepository,
    PLR: ProgressionLogRepository,
    MDV: MatchDemoValidator,
    RC: ReviewCreator,
    MSU: MatchStatsUpdater,
    SA: StageAdvancer,
{
    /// Create a new match completion saga.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        match_repo: Arc<TMR>,
        bracket_repo: Arc<TBR>,
        registration_repo: Arc<TRR>,
        standings_repo: Arc<TSTR>,
        saga_repo: Arc<SR>,
        progression_log_repo: Arc<PLR>,
        demo_validator: Arc<MDV>,
        review_creator: Arc<RC>,
        stats_updater: Arc<MSU>,
        stage_advancer: Arc<SA>,
    ) -> Self {
        Self {
            match_repo,
            bracket_repo,
            registration_repo,
            standings_repo,
            saga_repo,
            progression_log_repo,
            demo_validator,
            review_creator,
            stats_updater,
            stage_advancer,
            departed_forfeiter: None,
        }
    }

    /// Forfeit matches that progression seats a departed participant in
    /// (see [`Self::settle_departed`]).
    #[must_use]
    pub fn with_departed_forfeiter(
        mut self,
        forfeiter: Arc<dyn DepartedParticipantForfeiter>,
    ) -> Self {
        self.departed_forfeiter = Some(forfeiter);
        self
    }

    /// Forfeit and settle `match_id` if it is playable and seats a
    /// participant who has left the tournament.
    ///
    /// Withdrawal and disqualification forfeit the matches the participant
    /// is in *at that moment*. A match they only reach afterwards — the
    /// final they were already seated in while it waited for the other
    /// semi-final, the losers-bracket match their forfeited winners-bracket
    /// match drops them into — used to become playable with nobody to play
    /// it. Everything that makes a match playable calls this for it; the
    /// forfeit is then settled like any other, so it chains: the walkover
    /// winner moves on, and if *that* seats a departed participant the next
    /// match is forfeited in turn.
    ///
    /// Returns what was done, `None` if the match needed nothing.
    #[instrument(skip(self))]
    pub async fn settle_departed(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<Option<DepartureOutcome>, DomainError> {
        let Some(forfeiter) = &self.departed_forfeiter else {
            return Ok(None);
        };
        let Some(outcome) = forfeiter.forfeit_if_departed(match_id).await? else {
            return Ok(None);
        };
        info!(match_id = %match_id, ?outcome, "Forfeited a match seating a departed participant");
        self.settle_result_boxed(match_id).await?;
        Ok(Some(outcome))
    }

    /// Do for the matches `source_match_id` feeds what the saga does after
    /// seating participants in them: open each one that now has both
    /// participants, and walk it over if one of them has left the
    /// tournament ([`Self::settle_departed`]).
    ///
    /// For the manual progression endpoints, which seat participants through
    /// `ProgressionService` rather than this saga. Their own "newly ready"
    /// pass only looks at the processed match's bracket, so a loser dropped
    /// into the losers bracket — or a winner sent to the grand final — sat
    /// in a match that was never opened. The targets here are the same ones
    /// the saga uses: the match's winner and loser links.
    ///
    /// Returns the matches it opened.
    #[instrument(skip(self))]
    pub async fn settle_fed_matches(
        &self,
        source_match_id: TournamentMatchId,
    ) -> Result<Vec<TournamentMatchId>, DomainError> {
        let source = self
            .match_repo
            .find_by_id(source_match_id)
            .await?
            .ok_or(DomainError::TournamentMatchNotFound(source_match_id))?;
        let mut opened = Vec::new();
        for target_id in [source.winner_progresses_to, source.loser_progresses_to]
            .into_iter()
            .flatten()
        {
            if self.mark_ready_if_seated(target_id).await? {
                opened.push(target_id);
            }
            self.settle_departed(target_id).await?;
        }
        Ok(opened)
    }

    /// Open `match_id` (`pending → ready`) if both participants are seated.
    async fn mark_ready_if_seated(&self, match_id: TournamentMatchId) -> Result<bool, DomainError> {
        if let Some(target) = self.match_repo.find_by_id(match_id).await?
            && target.status == TournamentMatchStatus::Pending
            && target.has_both_participants()
        {
            self.match_repo
                .update_status(match_id, TournamentMatchStatus::Ready)
                .await?;
            return Ok(true);
        }
        Ok(false)
    }

    /// [`Self::settle_result`] behind a boxed future: settling a departure
    /// forfeit from inside a running saga re-enters the saga, and the
    /// recursion needs an indirection.
    fn settle_result_boxed(
        &self,
        match_id: TournamentMatchId,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<SettleOutcome, DomainError>> + Send + '_>,
    > {
        Box::pin(self.settle_result(match_id))
    }

    /// Execute the match completion saga.
    #[instrument(skip(self))]
    pub async fn execute_completion(
        &self,
        input: MatchCompletionInput,
    ) -> Result<SagaResult<MatchCompletionOutput>, DomainError> {
        let saga_coordinator = SagaCoordinator::new(Arc::clone(&self.saga_repo));

        // Create saga execution record
        let definition = self.definition();
        let context = SagaContext::with_match(
            input.match_id,
            self.get_tournament_id(input.match_id).await?,
        );
        let input_json = serde_json::to_value(&input)
            .map_err(|e| DomainError::Internal(format!("Failed to serialize input: {e}")))?;

        let mut execution = saga_coordinator
            .start_saga(&definition, context, input_json)
            .await?;

        // Execute the saga steps
        let result = self
            .run_steps(&saga_coordinator, &mut execution, input)
            .await;

        match result {
            Ok(output) => {
                saga_coordinator.complete_saga(&mut execution).await?;
                Ok(SagaResult::success(execution, output))
            }
            Err(DomainError::SagaPaused(ref msg)) => {
                saga_coordinator.pause_saga(&mut execution, msg).await?;
                Ok(SagaResult::paused(execution))
            }
            Err(e) => {
                // No compensation step: undoing a confirmed result would be
                // wrong, and every step here is idempotent — recovery is the
                // lifecycle re-drive pass, which retries this Failed row and
                // raises a progression-stall review if it has to give up
                // (P-180). The old compensate() undid nothing and stamped the
                // audit trail "compensated" anyway.
                saga_coordinator
                    .fail_saga(&mut execution, &e.to_string())
                    .await?;
                Err(e)
            }
        }
    }

    /// Whether `input` is still the result recorded on its match — the
    /// condition the saga itself enforces before progressing anything (see
    /// `ensure_result_stands`). Lets a re-drive retire a saga whose result was
    /// reverted or changed instead of failing it until it gives up.
    ///
    /// # Errors
    ///
    /// `TournamentMatchNotFound`, or a repository error.
    pub async fn result_still_stands(
        &self,
        input: &MatchCompletionInput,
    ) -> Result<bool, DomainError> {
        let match_ = self
            .match_repo
            .find_by_id(input.match_id)
            .await?
            .ok_or(DomainError::TournamentMatchNotFound(input.match_id))?;
        Ok(Self::ensure_result_stands(&match_, input).is_ok())
    }

    /// Continue the saga after a review has been resolved.
    ///
    /// This resumes from step 3 (get bracket) onward, skipping validation steps.
    #[instrument(skip(self))]
    pub async fn continue_after_review(
        &self,
        match_id: TournamentMatchId,
        input: MatchCompletionInput,
    ) -> Result<SagaResult<MatchCompletionOutput>, DomainError> {
        // Verify review is resolved
        let review = self.review_creator.get_for_match(match_id).await?;
        if let Some(ref review) = review {
            if review.status.is_pending() {
                return Err(DomainError::InvalidState(
                    "Review is still pending".to_string(),
                ));
            }
            if review.status == ResultReviewStatus::Rejected {
                return Err(DomainError::ResultRejectedByReview(review.id.to_string()));
            }
        }

        // Idempotency guard for the double-resume.
        //
        // `Acknowledged` is not a terminal review status, so both captains
        // acknowledging a roster-only review resumes this saga (running the
        // progression steps to completion) AND a subsequent admin `approve`
        // of that same non-terminal review resumes it a *second* time. The
        // standings step is now idempotent (it recomputes rather than adds),
        // but the best-effort player-stats step is not — a second resume
        // would double-count every participant's match/win/streak.
        //
        // Once a `match_completion` saga for this match has run to
        // completion, the progression effects are already applied, so any
        // further resume is a no-op. This does not affect the background
        // re-drive of a *failed* saga (that path goes through
        // `redrive_stuck_completion_sagas`, never here), which the derived
        // standings recompute makes safe on its own.
        //
        // Only a completion of *this* review's result counts: one created
        // after the review was raised. A completed saga from before it
        // belongs to an earlier result — one reverted since (a played
        // round-robin result keeps its completed saga across a revert, see
        // `clear_result`) — and skipping on it left the re-reported result's
        // standings and stage advancement undone.
        let reviewed_since = review.as_ref().map(|r| r.created_at);
        let prior_sagas = self.saga_repo.find_by_match(match_id).await?;
        if let Some(done) = prior_sagas.into_iter().find(|s| {
            s.saga_type == "match_completion"
                && s.is_completed()
                && reviewed_since.is_none_or(|since| s.created_at >= since)
        }) {
            info!(
                match_id = %match_id,
                saga_id = %done.id,
                "Match completion already applied; skipping duplicate review resume"
            );
            let output = MatchCompletionOutput {
                match_id,
                winner_next_match_id: None,
                loser_next_match_id: None,
                standings_updated: false,
                stage_advanced: false,
                review_pending: false,
                review_id: review.as_ref().map(|r| r.id),
                summary: "Match completion already applied; resume skipped".to_string(),
            };
            return Ok(SagaResult::success(done, output));
        }

        let saga_coordinator = SagaCoordinator::new(Arc::clone(&self.saga_repo));

        // Create a new saga execution for the continuation
        let definition = self.definition();
        let context = SagaContext::with_match(
            input.match_id,
            self.get_tournament_id(input.match_id).await?,
        );
        let input_json = serde_json::to_value(&input)
            .map_err(|e| DomainError::Internal(format!("Failed to serialize input: {e}")))?;

        let mut execution = saga_coordinator
            .start_saga(&definition, context, input_json)
            .await?;

        // Run from step 3 onward (skip validation and demo validation)
        let result = self
            .run_progression_steps(&saga_coordinator, &mut execution, input)
            .await;

        match result {
            Ok(output) => {
                saga_coordinator.complete_saga(&mut execution).await?;
                Ok(SagaResult::success(execution, output))
            }
            Err(e) => {
                // No compensation — see execute_completion's failure arm.
                saga_coordinator
                    .fail_saga(&mut execution, &e.to_string())
                    .await?;
                Err(e)
            }
        }
    }

    /// Bring the bracket in line with a result that was written outside the
    /// claim → confirm flow: a forfeit (admin, captain, no-show, withdrawal,
    /// disqualification), an admin score override, a dispute resolution, a
    /// double forfeit.
    ///
    /// Those paths write the match row and used to stop there — no standings
    /// recompute, no winner advancement, no groups → playoffs transition — so
    /// a group whose last match was forfeited or disputed never finished.
    /// This is the one entry point they share, and it reuses the normal
    /// completion machinery rather than re-implementing it:
    ///
    /// - **Decided match whose progression never ran** (no completed
    ///   `match_completion` saga for it — forfeits, and dispute resolutions on
    ///   the claim path): run the full saga with the result read off the row.
    ///   Demo validation is skipped (no claim id / forfeit), every progression
    ///   step is idempotent, and it records a saga row like any completion, so
    ///   the lifecycle re-drive covers a crash half-way.
    /// - **Anything else** — the result changed under a match that was already
    ///   progressed (override, overturn of a confirmed result), or the match
    ///   lost its result (rematch, double forfeit): recompute the derived
    ///   standings and re-run the stage-advancement check. Participants an
    ///   elimination result already seated are *not* moved — that remains the
    ///   explicit revert/reapply controls' job.
    ///
    /// Either way the match's player records are reconciled afterwards
    /// ([`Self::reconcile_match_records`]): a changed winner or a lost result
    /// changes who is credited with what.
    #[instrument(skip(self))]
    pub async fn settle_result(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<SettleOutcome, DomainError> {
        let outcome = self.settle_result_inner(match_id).await;
        self.reconcile_match_records(match_id).await;
        outcome
    }

    /// Reconcile the match's player records with its current result and
    /// lineups. Best-effort: logged on failure, since the change that
    /// prompted it has already been written.
    pub async fn reconcile_match_records(&self, match_id: TournamentMatchId) {
        if let Err(e) = self.stats_updater.reconcile_match_records(match_id).await {
            warn!(match_id = %match_id, error = %e, "Reconciling the match's player records failed");
        }
    }

    async fn settle_result_inner(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<SettleOutcome, DomainError> {
        let match_ = self
            .match_repo
            .find_by_id(match_id)
            .await?
            .ok_or(DomainError::TournamentMatchNotFound(match_id))?;

        if match_.status.is_decided()
            && let (Some(winner), Some(loser)) =
                (match_.winner_registration_id, match_.loser_registration_id)
        {
            let progressed = self
                .saga_repo
                .find_by_match(match_id)
                .await?
                .iter()
                .any(|s| s.saga_type == "match_completion" && s.is_completed());

            // "No completed saga" is not always "progression never ran": the
            // match's completion may be *paused* on a result review (demo
            // validation flagged it). Running the saga from here — with no
            // claim id, so demo validation is skipped — would advance the
            // bracket straight past that review. Leave progression to the
            // review's own resolution, which resumes it from the match row
            // (so it picks up whatever this ruling just wrote). Forfeits are
            // never under review, so only a `completed` match is held.
            //
            // "Pending review" means a review on the match's *current*
            // result (its latest claim) — a review left over from a result
            // that was since replayed does not hold anything up.
            if !progressed
                && match_.status == TournamentMatchStatus::Completed
                && self.match_repo.has_result_under_review(match_id).await?
            {
                info!(
                    match_id = %match_id,
                    "Settlement deferred: result review still pending"
                );
                // The ruling may have changed the winner or score on the row;
                // standings are derived from rows, so bring them in line now.
                // Only progression and stage advancement wait for the review
                // (the stage gate holds the latter on its own).
                let bracket = self
                    .bracket_repo
                    .find_by_id(match_.bracket_id)
                    .await?
                    .ok_or(DomainError::TournamentBracketNotFound(match_.bracket_id))?;
                if matches!(
                    bracket.bracket_type,
                    BracketType::RoundRobin | BracketType::Swiss
                ) {
                    self.standings_repo.recompute_bracket(bracket.id).await?;
                }
                return Ok(SettleOutcome {
                    progression_ran: false,
                    stage_advanced: false,
                });
            }

            if !progressed {
                let (winner_score, loser_score) =
                    if match_.participant1_registration_id == Some(winner) {
                        (match_.participant1_score, match_.participant2_score)
                    } else {
                        (match_.participant2_score, match_.participant1_score)
                    };
                let result = self
                    .execute_completion(MatchCompletionInput {
                        match_id,
                        winner_registration_id: winner,
                        loser_registration_id: loser,
                        winner_score,
                        loser_score,
                        is_forfeit: match_.status == TournamentMatchStatus::Forfeit,
                        saga_id: None,
                        result_claim_id: None,
                    })
                    .await?;
                return Ok(SettleOutcome {
                    progression_ran: result.success,
                    stage_advanced: result.output.is_some_and(|o| o.stage_advanced),
                });
            }
        }

        self.rederive_bracket(match_.bracket_id).await
    }

    /// Re-derive what a bracket computes from its match rows — the round-robin
    /// / Swiss standings and the stage-advancement check — without moving any
    /// participant.
    ///
    /// The settle step for a *correction* of a result that was already
    /// recorded (the admin score override): the corrected row must reach the
    /// standings, but a changed elimination winner is moved only by the
    /// explicit revert/reapply controls, never as a side effect.
    #[instrument(skip(self))]
    pub async fn rederive_bracket(
        &self,
        bracket_id: TournamentBracketId,
    ) -> Result<SettleOutcome, DomainError> {
        let bracket = self
            .bracket_repo
            .find_by_id(bracket_id)
            .await?
            .ok_or(DomainError::TournamentBracketNotFound(bracket_id))?;
        if matches!(
            bracket.bracket_type,
            BracketType::RoundRobin | BracketType::Swiss
        ) {
            self.standings_repo.recompute_bracket(bracket.id).await?;
        }
        let opened = self
            .stage_advancer
            .advance_if_stage_complete(bracket.id)
            .await?;

        Ok(SettleOutcome {
            progression_ran: false,
            stage_advanced: opened.is_some(),
        })
    }

    /// Re-run settlement for a whole stage: recompute every standings
    /// bracket in it, then run the stage-advancement check.
    ///
    /// This is the retry for settlement that failed *after* its result was
    /// written. A full completion leaves a saga row the lifecycle pass
    /// re-drives, but the re-derive path ([`Self::rederive_bracket`] — admin
    /// overrides, double forfeits, rulings on an already-progressed match)
    /// writes none, and neither does a forfeit whose handler died before it
    /// got to settle. The lifecycle pass calls this for every stage whose
    /// matches are all settled but which is still open; like everything it
    /// calls, it is idempotent and single-winner.
    #[instrument(skip(self))]
    pub async fn rederive_stage(
        &self,
        stage_id: TournamentStageId,
    ) -> Result<SettleOutcome, DomainError> {
        let brackets = self.bracket_repo.list_by_stage(stage_id).await?;
        for bracket in &brackets {
            if matches!(
                bracket.bracket_type,
                BracketType::RoundRobin | BracketType::Swiss
            ) {
                self.standings_repo.recompute_bracket(bracket.id).await?;
            }
        }
        let opened = match brackets.first() {
            Some(bracket) => {
                self.stage_advancer
                    .advance_if_stage_complete(bracket.id)
                    .await?
            }
            None => None,
        };
        Ok(SettleOutcome {
            progression_ran: false,
            stage_advanced: opened.is_some(),
        })
    }

    /// Run the saga steps in sequence.
    async fn run_steps(
        &self,
        saga_coordinator: &SagaCoordinator<SR>,
        execution: &mut SagaExecution,
        input: MatchCompletionInput,
    ) -> Result<MatchCompletionOutput, DomainError> {
        // Step 1: Validate and get match state
        let match_ = self
            .step_validate_match(saga_coordinator, execution, &input)
            .await?;

        // Step 2: Validate demos (if any linked)
        let review = self
            .step_validate_demos(saga_coordinator, execution, &input, &match_)
            .await?;

        // If review is pending, pause the saga
        if let Some(ref review) = review {
            if review.status.is_pending() {
                return Err(DomainError::SagaPaused(format!(
                    "Awaiting review {} resolution",
                    review.id
                )));
            }
            if review.status == ResultReviewStatus::Rejected {
                return Err(DomainError::ResultRejectedByReview(review.id.to_string()));
            }
        }

        // Steps 3-7: Bracket progression
        self.run_progression_steps_inner(saga_coordinator, execution, input, &match_)
            .await
    }

    /// Run only the progression steps (used for both initial and continuation).
    async fn run_progression_steps(
        &self,
        saga_coordinator: &SagaCoordinator<SR>,
        execution: &mut SagaExecution,
        input: MatchCompletionInput,
    ) -> Result<MatchCompletionOutput, DomainError> {
        // Re-fetch the match state
        let match_ = self
            .match_repo
            .find_by_id(input.match_id)
            .await?
            .ok_or(DomainError::TournamentMatchNotFound(input.match_id))?;
        // A review can resolve long after the result was recorded; the result
        // may have been reverted (or changed) in the meantime.
        Self::ensure_result_stands(&match_, &input)?;

        self.run_progression_steps_inner(saga_coordinator, execution, input, &match_)
            .await
    }

    /// Inner progression steps (steps 3-7).
    async fn run_progression_steps_inner(
        &self,
        saga_coordinator: &SagaCoordinator<SR>,
        execution: &mut SagaExecution,
        input: MatchCompletionInput,
        match_: &TournamentMatch,
    ) -> Result<MatchCompletionOutput, DomainError> {
        // Step 3: Get bracket info
        let bracket = self
            .step_get_bracket(saga_coordinator, execution, match_)
            .await?;

        // Step 4: Complete the match
        self.step_complete_match(saga_coordinator, execution, &input)
            .await?;

        // Step 5: Advance winner
        let winner_next_match_id = self
            .step_advance_winner(saga_coordinator, execution, match_, &input)
            .await?;

        // Step 6: Route loser
        let loser_next_match_id = self
            .step_route_loser(saga_coordinator, execution, match_, &input, &bracket)
            .await?;

        // Step 6.5: Mark newly ready matches
        self.step_mark_ready_matches(
            saga_coordinator,
            execution,
            winner_next_match_id,
            loser_next_match_id,
        )
        .await?;

        // Step 7: Update standings (if applicable)
        let standings_updated = self
            .step_update_standings(saga_coordinator, execution, match_, &bracket)
            .await?;

        // Step 7.5: Seed the next stage if this was the last group result
        let stage_advanced = self
            .step_advance_stage(saga_coordinator, execution, match_)
            .await?;

        // Step 7.7: Walk over any next match that just seated a departed
        // participant
        self.step_settle_departed(
            saga_coordinator,
            execution,
            [winner_next_match_id, loser_next_match_id],
        )
        .await?;

        // Step 8: Update player stats (best-effort, non-blocking)
        self.step_update_player_stats(saga_coordinator, execution, &input)
            .await;

        let mut output = MatchCompletionOutput {
            match_id: input.match_id,
            winner_next_match_id,
            loser_next_match_id,
            standings_updated,
            stage_advanced,
            review_pending: false,
            review_id: None,
            summary: String::new(),
        };
        output.summary = Self::build_summary(&output, &bracket);

        Ok(output)
    }

    // =========================================================================
    // SAGA STEPS
    // =========================================================================

    /// Refuse to progress a result the match no longer carries.
    ///
    /// Every path that starts this saga decides the match first: claim
    /// confirmation writes the result in the same transaction as the
    /// confirmation, the forfeit paths write the walkover, and
    /// `settle_result` reads its input off a decided row. So when the saga
    /// runs, the match is decided with exactly the input's winner and loser —
    /// unless the result was taken back (revert) or changed (a ruling) since
    /// the saga's input was captured: a failed saga re-driven later, or a
    /// paused one resumed when its review resolves. Progressing it then would
    /// re-complete a reopened match with the reverted result and seat its
    /// winner again, so it is refused instead.
    fn ensure_result_stands(
        match_: &TournamentMatch,
        input: &MatchCompletionInput,
    ) -> Result<(), DomainError> {
        if match_.status.is_decided()
            && match_.winner_registration_id == Some(input.winner_registration_id)
            && match_.loser_registration_id == Some(input.loser_registration_id)
        {
            return Ok(());
        }
        Err(DomainError::Conflict(format!(
            "Match {} no longer carries this result (it is {}{}); it was reverted or \
             changed after the completion was started, so the completion is not applied",
            match_.id,
            match_.status,
            match_
                .winner_registration_id
                .map(|w| format!(", won by {w}"))
                .unwrap_or_default(),
        )))
    }

    /// Step 1: Validate the match state.
    async fn step_validate_match(
        &self,
        saga_coordinator: &SagaCoordinator<SR>,
        execution: &mut SagaExecution,
        input: &MatchCompletionInput,
    ) -> Result<TournamentMatch, DomainError> {
        const STEP_NAME: &str = "validate_match";

        let match_ = self
            .match_repo
            .find_by_id(input.match_id)
            .await?
            .ok_or(DomainError::TournamentMatchNotFound(input.match_id))?;

        // The result this saga progresses must still be the match's result.
        if let Err(e) = Self::ensure_result_stands(&match_, input) {
            saga_coordinator
                .fail_step(execution, STEP_NAME, &e.to_string())
                .await?;
            return Err(e);
        }

        // Validate participants
        let p1 = match_.participant1_registration_id;
        let p2 = match_.participant2_registration_id;

        let valid_winner =
            p1 == Some(input.winner_registration_id) || p2 == Some(input.winner_registration_id);
        let valid_loser =
            p1 == Some(input.loser_registration_id) || p2 == Some(input.loser_registration_id);

        if !valid_winner || !valid_loser {
            let err = "Winner or loser is not a participant in this match".to_string();
            saga_coordinator
                .fail_step(execution, STEP_NAME, &err)
                .await?;
            return Err(DomainError::InvalidState(err));
        }

        // Validate they are different
        if input.winner_registration_id == input.loser_registration_id {
            let err = "Winner and loser cannot be the same".to_string();
            saga_coordinator
                .fail_step(execution, STEP_NAME, &err)
                .await?;
            return Err(DomainError::InvalidState(err));
        }

        saga_coordinator
            .complete_step(execution, STEP_NAME, None)
            .await?;

        info!(
            match_id = %input.match_id,
            "Match validated for completion"
        );

        Ok(match_)
    }

    /// Step 2: Validate demos linked to the match.
    async fn step_validate_demos(
        &self,
        saga_coordinator: &SagaCoordinator<SR>,
        execution: &mut SagaExecution,
        input: &MatchCompletionInput,
        match_: &TournamentMatch,
    ) -> Result<Option<ResultReview>, DomainError> {
        const STEP_NAME: &str = "validate_demos";

        // Skip for forfeits (no demos to validate)
        if input.is_forfeit {
            saga_coordinator
                .complete_step(
                    execution,
                    STEP_NAME,
                    Some(serde_json::json!({"action": "skipped_forfeit"})),
                )
                .await?;
            return Ok(None);
        }

        // Skip if no result claim ID
        let Some(claim_id) = input.result_claim_id else {
            saga_coordinator
                .complete_step(
                    execution,
                    STEP_NAME,
                    Some(serde_json::json!({"action": "no_claim_id"})),
                )
                .await?;
            return Ok(None);
        };

        // Validate demos via the trait
        let outcomes = self
            .demo_validator
            .validate_match_demos(input.match_id, claim_id)
            .await?;

        // If no issues found, skip review
        if outcomes.is_empty() {
            saga_coordinator
                .complete_step(
                    execution,
                    STEP_NAME,
                    Some(serde_json::json!({"action": "all_valid"})),
                )
                .await?;
            return Ok(None);
        }

        // Determine captain registration IDs
        let captain1 = match_
            .participant1_registration_id
            .ok_or_else(|| DomainError::InvalidState("Match participant 1 not set".to_string()))?;
        let captain2 = match_
            .participant2_registration_id
            .ok_or_else(|| DomainError::InvalidState("Match participant 2 not set".to_string()))?;

        // Create review if issues found
        let review = self
            .review_creator
            .create_if_needed(claim_id, input.match_id, &outcomes, captain1, captain2)
            .await?;

        if let Some(ref review) = review {
            saga_coordinator
                .complete_step(
                    execution,
                    STEP_NAME,
                    Some(serde_json::json!({
                        "action": "review_created",
                        "review_id": review.id.to_string(),
                        "status": review.status.to_string()
                    })),
                )
                .await?;

            info!(
                match_id = %input.match_id,
                review_id = %review.id,
                "Demo validation review created"
            );
        } else {
            saga_coordinator
                .complete_step(
                    execution,
                    STEP_NAME,
                    Some(serde_json::json!({"action": "no_review_needed"})),
                )
                .await?;
        }

        Ok(review)
    }

    /// Step 3: Get bracket information.
    async fn step_get_bracket(
        &self,
        saga_coordinator: &SagaCoordinator<SR>,
        execution: &mut SagaExecution,
        match_: &TournamentMatch,
    ) -> Result<TournamentBracket, DomainError> {
        const STEP_NAME: &str = "get_bracket";

        let bracket = self
            .bracket_repo
            .find_by_id(match_.bracket_id)
            .await?
            .ok_or(DomainError::TournamentBracketNotFound(match_.bracket_id))?;

        saga_coordinator
            .complete_step(execution, STEP_NAME, None)
            .await?;

        Ok(bracket)
    }

    /// Step 4: Complete the match (idempotent — skips if already completed).
    async fn step_complete_match(
        &self,
        saga_coordinator: &SagaCoordinator<SR>,
        execution: &mut SagaExecution,
        input: &MatchCompletionInput,
    ) -> Result<(), DomainError> {
        const STEP_NAME: &str = "complete_match";

        let match_ = self
            .match_repo
            .find_by_id(input.match_id)
            .await?
            .ok_or(DomainError::TournamentMatchNotFound(input.match_id))?;

        // Every path that starts this saga records the result on the match
        // first (claim confirmation in the same transaction, the forfeit
        // paths, settlement reading a decided row), so there is nothing to
        // write here — only to confirm the result is still there. It used to
        // submit the input's result when the match was not decided, which
        // undid a revert that landed after step 1 validated the match (demo
        // validation in between makes that window real): the reopened match
        // was completed again with the reverted result.
        if let Err(e) = Self::ensure_result_stands(&match_, input) {
            saga_coordinator
                .fail_step(execution, STEP_NAME, &e.to_string())
                .await?;
            return Err(e);
        }

        saga_coordinator
            .complete_step(
                execution,
                STEP_NAME,
                Some(serde_json::json!({
                    "action": "already_completed",
                    "status": match_.status.to_string(),
                    "winner_id": input.winner_registration_id.to_string()
                })),
            )
            .await?;

        Ok(())
    }

    /// Step 5: Advance winner to next match.
    async fn step_advance_winner(
        &self,
        saga_coordinator: &SagaCoordinator<SR>,
        execution: &mut SagaExecution,
        match_: &TournamentMatch,
        input: &MatchCompletionInput,
    ) -> Result<Option<TournamentMatchId>, DomainError> {
        const STEP_NAME: &str = "advance_winner";

        // Check if there's a next match for the winner
        let Some(next_match_id) = match_.winner_progresses_to else {
            // No next match - this was the final
            saga_coordinator
                .complete_step(
                    execution,
                    STEP_NAME,
                    Some(serde_json::json!({ "action": "no_progression_needed" })),
                )
                .await?;
            return Ok(None);
        };

        // Get the registration info for populating the next match
        let registration = self
            .registration_repo
            .find_by_id(input.winner_registration_id)
            .await?
            .ok_or(DomainError::TournamentRegistrationNotFound(
                input.winner_registration_id,
            ))?;

        // Determine which slot the winner goes to
        let target_slot = self
            .determine_target_slot(match_, next_match_id, true)
            .await?;

        // Assign the winner to the next match
        self.match_repo
            .assign_participant(
                next_match_id,
                target_slot,
                input.winner_registration_id,
                registration.participant_name.clone(),
                registration.participant_logo_url.clone(),
                registration.seed,
            )
            .await?;

        // Log the progression
        self.progression_log_repo
            .log(CreateProgressionLog {
                source_match_id: input.match_id,
                target_match_id: Some(next_match_id),
                registration_id: input.winner_registration_id,
                progression_type: ProgressionType::WinnerAdvance,
                target_position: Some(if target_slot == ParticipantSlot::One {
                    1
                } else {
                    2
                }),
                saga_id: Some(execution.id),
            })
            .await?;

        saga_coordinator
            .complete_step(
                execution,
                STEP_NAME,
                Some(serde_json::json!({
                    "next_match_id": next_match_id.to_string(),
                    "slot": format!("{:?}", target_slot)
                })),
            )
            .await?;

        info!(
            match_id = %input.match_id,
            next_match_id = %next_match_id,
            winner = %input.winner_registration_id,
            "Winner advanced"
        );

        Ok(Some(next_match_id))
    }

    /// Step 6: Route loser.
    async fn step_route_loser(
        &self,
        saga_coordinator: &SagaCoordinator<SR>,
        execution: &mut SagaExecution,
        match_: &TournamentMatch,
        input: &MatchCompletionInput,
        bracket: &TournamentBracket,
    ) -> Result<Option<TournamentMatchId>, DomainError> {
        const STEP_NAME: &str = "route_loser";

        // Check if this bracket has loser progression (double elimination)
        let Some(loser_match_id) = match_.loser_progresses_to else {
            // No loser bracket - loser is eliminated
            let progression_type = match bracket.bracket_type {
                BracketType::RoundRobin | BracketType::Swiss => {
                    // Not really eliminated in these formats
                    saga_coordinator
                        .complete_step(
                            execution,
                            STEP_NAME,
                            Some(serde_json::json!({ "action": "not_applicable" })),
                        )
                        .await?;
                    return Ok(None);
                }
                _ => ProgressionType::LoserEliminate,
            };

            // Log the elimination
            self.progression_log_repo
                .log(CreateProgressionLog {
                    source_match_id: input.match_id,
                    target_match_id: None,
                    registration_id: input.loser_registration_id,
                    progression_type,
                    target_position: None,
                    saga_id: Some(execution.id),
                })
                .await?;

            saga_coordinator
                .complete_step(
                    execution,
                    STEP_NAME,
                    Some(serde_json::json!({ "action": "eliminated" })),
                )
                .await?;

            info!(
                match_id = %input.match_id,
                loser = %input.loser_registration_id,
                "Loser eliminated"
            );

            return Ok(None);
        };

        // Get the registration info
        let registration = self
            .registration_repo
            .find_by_id(input.loser_registration_id)
            .await?
            .ok_or(DomainError::TournamentRegistrationNotFound(
                input.loser_registration_id,
            ))?;

        // Determine which slot the loser goes to
        let target_slot = self
            .determine_target_slot(match_, loser_match_id, false)
            .await?;

        // Assign the loser to the losers bracket match
        self.match_repo
            .assign_participant(
                loser_match_id,
                target_slot,
                input.loser_registration_id,
                registration.participant_name.clone(),
                registration.participant_logo_url.clone(),
                registration.seed,
            )
            .await?;

        // Log the progression
        self.progression_log_repo
            .log(CreateProgressionLog {
                source_match_id: input.match_id,
                target_match_id: Some(loser_match_id),
                registration_id: input.loser_registration_id,
                progression_type: ProgressionType::LoserDrop,
                target_position: Some(if target_slot == ParticipantSlot::One {
                    1
                } else {
                    2
                }),
                saga_id: Some(execution.id),
            })
            .await?;

        saga_coordinator
            .complete_step(
                execution,
                STEP_NAME,
                Some(serde_json::json!({
                    "target_match_id": loser_match_id.to_string(),
                    "slot": format!("{:?}", target_slot)
                })),
            )
            .await?;

        info!(
            match_id = %input.match_id,
            loser_match_id = %loser_match_id,
            loser = %input.loser_registration_id,
            "Loser dropped to losers bracket"
        );

        Ok(Some(loser_match_id))
    }

    /// Step 6.5: Mark target matches as Ready if both participants are now assigned.
    async fn step_mark_ready_matches(
        &self,
        saga_coordinator: &SagaCoordinator<SR>,
        execution: &mut SagaExecution,
        winner_next_match_id: Option<TournamentMatchId>,
        loser_next_match_id: Option<TournamentMatchId>,
    ) -> Result<(), DomainError> {
        const STEP_NAME: &str = "mark_ready_matches";
        let mut newly_ready = Vec::new();

        for target_id in [winner_next_match_id, loser_next_match_id]
            .into_iter()
            .flatten()
        {
            if self.mark_ready_if_seated(target_id).await? {
                newly_ready.push(target_id.to_string());
            }
        }

        saga_coordinator
            .complete_step(
                execution,
                STEP_NAME,
                Some(serde_json::json!({ "newly_ready": newly_ready })),
            )
            .await?;

        if !newly_ready.is_empty() {
            info!(matches = ?newly_ready, "Marked matches as ready");
        }

        Ok(())
    }

    /// Step 7: Update standings (for round robin/swiss).
    async fn step_update_standings(
        &self,
        saga_coordinator: &SagaCoordinator<SR>,
        execution: &mut SagaExecution,
        match_: &TournamentMatch,
        bracket: &TournamentBracket,
    ) -> Result<bool, DomainError> {
        const STEP_NAME: &str = "update_standings";

        // Only update standings for round robin and swiss formats
        let needs_standings = matches!(
            bracket.bracket_type,
            BracketType::RoundRobin | BracketType::Swiss
        );

        if !needs_standings {
            saga_coordinator
                .complete_step(
                    execution,
                    STEP_NAME,
                    Some(serde_json::json!({ "action": "not_applicable" })),
                )
                .await?;
            return Ok(false);
        }

        // Recompute the bracket from its completed match rows instead of
        // adding this match's deltas. `step_complete_match` has already
        // persisted the winner/loser on the row, so this result is
        // included — and because the write is a pure function of those
        // rows, a saga re-drive (or an admin approving a review that was
        // already resumed by captain acknowledgment) converges on the same
        // numbers instead of counting the match twice.
        self.standings_repo
            .recompute_bracket(match_.bracket_id)
            .await?;

        saga_coordinator
            .complete_step(
                execution,
                STEP_NAME,
                Some(serde_json::json!({
                    "bracket_type": format!("{:?}", bracket.bracket_type),
                    "standings_updated": true
                })),
            )
            .await?;

        info!(
            bracket_id = %match_.bracket_id,
            "Standings updated"
        );

        Ok(true)
    }

    /// Step 7.5: Seed the next stage when this result finished a group stage.
    ///
    /// Until this step existed the groups → playoffs transition lived only in
    /// `ProgressionService::process_match_completion`, which nothing but the
    /// admin reapply endpoint calls — so a groups-and-playoffs cup whose
    /// results arrived the normal way (captain claim + confirm, forfeit,
    /// review) sat at "every group match complete, playoffs pending" for
    /// good. Runs after the standings recompute because the seeding reads
    /// them; idempotent because the advancer skips a stage already completed.
    async fn step_advance_stage(
        &self,
        saga_coordinator: &SagaCoordinator<SR>,
        execution: &mut SagaExecution,
        match_: &TournamentMatch,
    ) -> Result<bool, DomainError> {
        const STEP_NAME: &str = "advance_stage";

        let opened = self
            .stage_advancer
            .advance_if_stage_complete(match_.bracket_id)
            .await?;

        let output = match opened {
            Some(stage_id) => serde_json::json!({
                "action": "next_stage_seeded",
                "stage_id": stage_id.to_string(),
            }),
            None => serde_json::json!({ "action": "not_applicable" }),
        };
        saga_coordinator
            .complete_step(execution, STEP_NAME, Some(output))
            .await?;

        if let Some(stage_id) = opened {
            info!(
                match_id = %match_.id,
                stage_id = %stage_id,
                "Group stage complete; next stage seeded"
            );
        }

        Ok(opened.is_some())
    }

    /// Step 7.7: forfeit the matches this result fed if they are now
    /// playable against a participant who has left the tournament.
    ///
    /// Recording the forfeit is part of this saga (a failure fails the step
    /// and the re-drive retries it). *Settling* it is a completion of its
    /// own, with its own saga row and its own re-drive, so a failure there
    /// is logged rather than failing this match's completion.
    async fn step_settle_departed(
        &self,
        saga_coordinator: &SagaCoordinator<SR>,
        execution: &mut SagaExecution,
        targets: [Option<TournamentMatchId>; 2],
    ) -> Result<(), DomainError> {
        const STEP_NAME: &str = "settle_departed";
        let mut walked_over = Vec::new();

        if let Some(forfeiter) = &self.departed_forfeiter {
            for target_id in targets.into_iter().flatten() {
                let outcome = match forfeiter.forfeit_if_departed(target_id).await {
                    Ok(outcome) => outcome,
                    Err(e) => {
                        saga_coordinator
                            .fail_step(execution, STEP_NAME, &e.to_string())
                            .await?;
                        return Err(e);
                    }
                };
                let Some(outcome) = outcome else { continue };
                walked_over.push(serde_json::json!({
                    "match_id": target_id.to_string(),
                    "outcome": format!("{outcome:?}"),
                }));
                info!(
                    match_id = %target_id,
                    ?outcome,
                    "Forfeited a match seating a departed participant"
                );
                if let Err(e) = self.settle_result_boxed(target_id).await {
                    warn!(
                        match_id = %target_id,
                        error = %e,
                        "Settling a departure forfeit failed; left for the lifecycle re-drive"
                    );
                }
            }
        }

        saga_coordinator
            .complete_step(
                execution,
                STEP_NAME,
                Some(serde_json::json!({ "walked_over": walked_over })),
            )
            .await?;

        Ok(())
    }

    /// Step 8: Update player stats (best-effort).
    ///
    /// This step is non-critical — if it fails, we log and continue.
    /// Stats can be recalculated later from match history.
    async fn step_update_player_stats(
        &self,
        saga_coordinator: &SagaCoordinator<SR>,
        execution: &mut SagaExecution,
        input: &MatchCompletionInput,
    ) {
        const STEP_NAME: &str = "update_player_stats";

        // Skip for forfeits (no meaningful stats to update)
        if input.is_forfeit {
            let _ = saga_coordinator
                .complete_step(
                    execution,
                    STEP_NAME,
                    Some(serde_json::json!({"action": "skipped_forfeit"})),
                )
                .await;
            return;
        }

        match self
            .stats_updater
            .update_player_stats(
                input.match_id,
                input.winner_registration_id,
                input.loser_registration_id,
                input.is_forfeit,
            )
            .await
        {
            Ok(()) => {
                let _ = saga_coordinator
                    .complete_step(
                        execution,
                        STEP_NAME,
                        Some(serde_json::json!({"action": "stats_updated"})),
                    )
                    .await;
                info!(
                    match_id = %input.match_id,
                    "Player stats updated"
                );
            }
            Err(e) => {
                // Log but don't fail the saga — stats are non-critical
                warn!(
                    match_id = %input.match_id,
                    error = %e,
                    "Failed to update player stats (non-critical)"
                );
                let _ = saga_coordinator
                    .complete_step(
                        execution,
                        STEP_NAME,
                        Some(serde_json::json!({
                            "action": "failed_non_critical",
                            "error": e.to_string()
                        })),
                    )
                    .await;
            }
        }
    }

    // =========================================================================
    // HELPERS
    // =========================================================================

    /// Get tournament ID from match.
    async fn get_tournament_id(
        &self,
        match_id: TournamentMatchId,
    ) -> Result<portal_core::TournamentId, DomainError> {
        let match_ = self
            .match_repo
            .find_by_id(match_id)
            .await?
            .ok_or(DomainError::TournamentMatchNotFound(match_id))?;
        Ok(match_.tournament_id)
    }

    fn definition(&self) -> SagaDefinition {
        SagaDefinition::new("match_completion", 2).with_max_retries(3)
    }

    /// Determine which slot (1 or 2) a participant should go to in the target match.
    async fn determine_target_slot(
        &self,
        source_match: &TournamentMatch,
        target_match_id: TournamentMatchId,
        _is_winner: bool,
    ) -> Result<ParticipantSlot, DomainError> {
        // Get the target match to check sources
        let target_match = self
            .match_repo
            .find_by_id(target_match_id)
            .await?
            .ok_or(DomainError::TournamentMatchNotFound(target_match_id))?;

        // Check which slot expects input from this match
        // Check participant 1 source
        if let Some(MatchParticipantSource::WinnerOf(pos) | MatchParticipantSource::LoserOf(pos)) =
            &target_match.participant1_source
            && pos == &source_match.bracket_position
        {
            return Ok(ParticipantSlot::One);
        }

        // Check participant 2 source
        if let Some(MatchParticipantSource::WinnerOf(pos) | MatchParticipantSource::LoserOf(pos)) =
            &target_match.participant2_source
            && pos == &source_match.bracket_position
        {
            return Ok(ParticipantSlot::Two);
        }

        // Default to slot 1 if neither slot is assigned (shouldn't happen in well-formed brackets)
        if target_match.participant1_registration_id.is_none() {
            Ok(ParticipantSlot::One)
        } else {
            Ok(ParticipantSlot::Two)
        }
    }

    fn build_summary(output: &MatchCompletionOutput, bracket: &TournamentBracket) -> String {
        let mut parts = Vec::new();

        parts.push("Match completed".to_string());

        if output.winner_next_match_id.is_some() {
            parts.push("winner advanced to next match".to_string());
        } else {
            parts.push("winner crowned as champion".to_string());
        }

        if output.loser_next_match_id.is_some() {
            parts.push("loser dropped to losers bracket".to_string());
        } else if matches!(
            bracket.bracket_type,
            BracketType::SingleElim | BracketType::Winners | BracketType::Losers
        ) {
            parts.push("loser eliminated".to_string());
        }

        if output.standings_updated {
            parts.push("standings updated".to_string());
        }

        if output.stage_advanced {
            parts.push("next stage seeded".to_string());
        }

        parts.join(", ")
    }
}

#[async_trait]
impl<TMR, TBR, TRR, TSTR, SR, PLR, MDV, RC, MSU, SA> Saga
    for MatchCompletionSaga<TMR, TBR, TRR, TSTR, SR, PLR, MDV, RC, MSU, SA>
where
    TMR: TournamentMatchRepository,
    TBR: TournamentBracketRepository,
    TRR: TournamentRegistrationRepository,
    TSTR: TournamentStandingsRepository,
    SR: SagaExecutionRepository,
    PLR: ProgressionLogRepository,
    MDV: MatchDemoValidator,
    RC: ReviewCreator,
    MSU: MatchStatsUpdater,
    SA: StageAdvancer,
{
    type Input = MatchCompletionInput;
    type Output = MatchCompletionOutput;

    fn definition(&self) -> SagaDefinition {
        self.definition()
    }

    async fn execute(&self, input: Self::Input) -> Result<SagaResult<Self::Output>, DomainError> {
        self.execute_completion(input).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_match_completion_input_creation() {
        let input = MatchCompletionInput {
            match_id: TournamentMatchId::new(),
            winner_registration_id: TournamentRegistrationId::new(),
            loser_registration_id: TournamentRegistrationId::new(),
            winner_score: 2,
            loser_score: 1,
            is_forfeit: false,
            saga_id: None,
            result_claim_id: None,
        };

        assert_eq!(input.winner_score, 2);
        assert_eq!(input.loser_score, 1);
        assert!(!input.is_forfeit);
        assert!(input.saga_id.is_none());
    }

    #[test]
    fn test_match_completion_input_forfeit() {
        let input = MatchCompletionInput {
            match_id: TournamentMatchId::new(),
            winner_registration_id: TournamentRegistrationId::new(),
            loser_registration_id: TournamentRegistrationId::new(),
            winner_score: 0,
            loser_score: 0,
            is_forfeit: true,
            saga_id: Some(SagaId::new()),
            result_claim_id: None,
        };

        assert!(input.is_forfeit);
        assert!(input.saga_id.is_some());
    }

    #[test]
    fn test_match_completion_output_creation() {
        let output = MatchCompletionOutput {
            match_id: TournamentMatchId::new(),
            winner_next_match_id: Some(TournamentMatchId::new()),
            loser_next_match_id: None,
            standings_updated: false,
            stage_advanced: false,
            review_pending: false,
            review_id: None,
            summary: "Match completed".to_string(),
        };

        assert!(output.winner_next_match_id.is_some());
        assert!(output.loser_next_match_id.is_none());
        assert!(!output.standings_updated);
    }

    #[test]
    fn test_match_completion_output_with_standings() {
        let output = MatchCompletionOutput {
            match_id: TournamentMatchId::new(),
            winner_next_match_id: None,
            loser_next_match_id: None,
            standings_updated: true,
            stage_advanced: false,
            review_pending: false,
            review_id: None,
            summary: "Match completed, standings updated".to_string(),
        };

        assert!(output.standings_updated);
        assert!(output.summary.contains("standings"));
    }

    #[test]
    fn test_match_completion_input_serialization() {
        let input = MatchCompletionInput {
            match_id: TournamentMatchId::new(),
            winner_registration_id: TournamentRegistrationId::new(),
            loser_registration_id: TournamentRegistrationId::new(),
            winner_score: 3,
            loser_score: 2,
            is_forfeit: false,
            saga_id: None,
            result_claim_id: None,
        };

        // Test that serialization works
        let json = serde_json::to_string(&input).expect("Should serialize");
        assert!(json.contains("winner_score"));
        assert!(json.contains("loser_score"));

        // Test deserialization
        let deserialized: MatchCompletionInput =
            serde_json::from_str(&json).expect("Should deserialize");
        assert_eq!(deserialized.winner_score, 3);
        assert_eq!(deserialized.loser_score, 2);
    }

    #[test]
    fn test_match_completion_output_serialization() {
        let output = MatchCompletionOutput {
            match_id: TournamentMatchId::new(),
            winner_next_match_id: Some(TournamentMatchId::new()),
            loser_next_match_id: Some(TournamentMatchId::new()),
            standings_updated: true,
            stage_advanced: false,
            review_pending: false,
            review_id: None,
            summary: "All done".to_string(),
        };

        let json = serde_json::to_string(&output).expect("Should serialize");
        assert!(json.contains("standings_updated"));
        assert!(json.contains("All done"));
    }
}
