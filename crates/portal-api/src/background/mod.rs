//! Background lifecycle automation.
//!
//! Until this module existed, the only background work in the server was the
//! veto timeout-warning loop — every other lifecycle step (opening check-in
//! windows, creating veto sessions, processing no-shows, sweeping evidence)
//! required a human with admin credentials to drive the state machine by
//! hand. The loop here makes tournaments run themselves:
//!
//! 1. **Check-in windows** — matches in `scheduled` whose `scheduled_at`
//!    falls inside the lead window transition to `checking_in` and get a
//!    check-in deadline stamped.
//! 2. **Veto sessions** — when the tournament configures a default map-veto
//!    format, a session is created, started, and coin-flipped as the window
//!    opens, so the match is veto-gated before anyone checks in.
//! 3. **No-shows** — matches still in `checking_in` past their deadline are
//!    forfeited against the absent side (or double-forfeited when nobody
//!    showed up).
//! 4. **Result auto-confirmation** — pending result claims whose
//!    `auto_confirm_at` deadline has passed are confirmed and their
//!    match-completion saga is executed, exactly as a manual opponent
//!    confirm would, so ignored claims can no longer stall a bracket.
//! 5. **Stuck completion sagas** — `match_completion` sagas left `failed`
//!    (or `running` past a deadline, e.g. the process died mid-flight) are
//!    re-driven, so a saga that blew up *after* the claim was already
//!    confirmed no longer strands the winner outside the next round.
//! 6. **Evidence hygiene** — expired evidence is processed and stale pending
//!    uploads are cleaned, on a slower cadence.
//!
//! `run_lifecycle_pass` is a single, side-effect-complete pass so
//! integration tests can drive it deterministically; `spawn_lifecycle_task`
//! wraps it in the interval/shutdown loop pattern shared with the veto
//! timeout task.

use crate::handlers::veto::{resolve_match_veto_format, resolve_side_selection_mode};
use crate::state::AppState;
use chrono::{Duration as ChronoDuration, Utc};
use portal_core::DomainError;
use portal_core::types::{StageStatus, TournamentMatchStatus};
use portal_db::adapters::PgSagaExecutionRepository;
use portal_domain::entities::forfeit::ForfeitTrigger;
use portal_domain::entities::match_lifecycle::TransitionTrigger;
use portal_domain::entities::result_claim::ResultClaim;
use portal_domain::entities::saga::StepStatus;
use portal_domain::entities::tournament::TournamentMatch;
use portal_domain::repositories::tournament::{
    TournamentMapPoolRepository as _, TournamentMatchRepository as _,
    TournamentStageRepository as _,
};
use portal_domain::services::NotificationEvent;
use portal_domain::services::tournament::{
    MatchCompletionInput, MatchStatusTransitioner as _, SagaCoordinator,
};
use rand::Rng;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::interval;
use tracing::{error, info, warn};

/// Tuning for the lifecycle automation loop. All values overridable via
/// `PORTAL_LIFECYCLE_*` environment variables.
#[derive(Debug, Clone)]
pub struct LifecycleConfig {
    /// How often the loop wakes up.
    pub tick_interval: Duration,
    /// How long before `scheduled_at` the check-in window opens.
    pub check_in_lead: ChronoDuration,
    /// How long after the window opens before absentees are no-showed.
    pub check_in_grace: ChronoDuration,
    /// Age after which pending (never-completed) evidence uploads are
    /// cleaned up.
    pub evidence_stale_max_age: ChronoDuration,
    /// Run the evidence sweep every N ticks (it is cheap but there is no
    /// reason to run it every few seconds).
    pub evidence_sweep_every: u32,
    /// How long a `running` saga may stay running before the re-drive pass
    /// assumes its owner died and takes it over.
    pub saga_stuck_after: ChronoDuration,
    /// Max rows pulled per query per tick — backpressure bound.
    pub batch_limit: i64,
    /// How long a started veto may sit in `coin_flip` before the pass flips
    /// it. Nothing in the product flips a coin by itself once both sides
    /// have checked in; the grace only leaves room for a deliberate flip
    /// (an admin, the e2e fixture) to land first.
    pub veto_coin_flip_grace: ChronoDuration,
}

impl LifecycleConfig {
    /// Build from environment, falling back to defaults.
    #[must_use]
    pub fn from_env() -> Self {
        fn env_u64(key: &str, default: u64) -> u64 {
            std::env::var(key)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(default)
        }
        Self {
            tick_interval: Duration::from_secs(env_u64("PORTAL_LIFECYCLE_INTERVAL_SECS", 30)),
            check_in_lead: ChronoDuration::minutes(
                i64::try_from(env_u64("PORTAL_CHECKIN_LEAD_MINUTES", 15)).unwrap_or(15),
            ),
            check_in_grace: ChronoDuration::minutes(
                i64::try_from(env_u64("PORTAL_CHECKIN_GRACE_MINUTES", 20)).unwrap_or(20),
            ),
            veto_coin_flip_grace: ChronoDuration::seconds(
                i64::try_from(env_u64("PORTAL_VETO_COIN_FLIP_GRACE_SECS", 15)).unwrap_or(15),
            ),
            evidence_stale_max_age: ChronoDuration::hours(
                i64::try_from(env_u64("PORTAL_EVIDENCE_STALE_HOURS", 24)).unwrap_or(24),
            ),
            evidence_sweep_every: 20,
            saga_stuck_after: ChronoDuration::minutes(
                i64::try_from(env_u64("PORTAL_SAGA_STUCK_MINUTES", 10)).unwrap_or(10),
            ),
            batch_limit: 100,
        }
    }
}

/// What a single pass did — returned for observability and tests.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LifecyclePassSummary {
    /// Matches transitioned `scheduled` → `checking_in`.
    pub check_in_windows_opened: u32,
    /// Veto sessions auto-created (created + started + coin-flipped).
    pub veto_sessions_created: u32,
    /// Matches forfeited (single no-show).
    pub no_shows_forfeited: u32,
    /// Veto turns auto-acted after their deadline passed.
    pub veto_timeouts_processed: u32,
    /// Pre-created veto sessions started because their match reached pick/ban
    /// without the check-in hook starting them (admin override, hook failure).
    pub veto_sessions_started: u32,
    /// Coin flips performed by the pass after the grace elapsed unflipped.
    pub veto_coin_flips_auto: u32,
    /// Matches double-forfeited (nobody showed).
    pub double_forfeits: u32,
    /// Partially-opened check-in windows repaired (`checking_in` with a
    /// NULL `check_in_deadline`).
    pub check_in_deadlines_repaired: u32,
    /// Result claims auto-confirmed past their `auto_confirm_at` deadline.
    pub claims_auto_confirmed: u32,
    /// Pending schedule proposals expired past their deadline.
    pub proposals_expired: u32,
    /// Failed/stuck `match_completion` sagas successfully re-driven.
    pub sagas_redriven: u32,
    /// Stages whose results were all in but had never been settled, and
    /// which this pass advanced (next stage seeded).
    pub stages_advanced: u32,
    /// Finished-but-open stages the sweep gave up on this pass (logged at
    /// error level; not retried until one of their matches changes).
    pub stages_stalled: u32,
    /// Evidence records expired.
    pub evidence_expired: u32,
    /// Stale pending evidence records cleaned.
    pub evidence_stale_cleaned: u32,
    /// Game servers marked offline for missing agent heartbeats.
    pub game_servers_marked_offline: u32,
    /// Queued reservations allocated + loaded this pass.
    pub reservations_allocated: u32,
    /// Stuck/silent reservations re-driven or reconciled.
    pub reservations_reconciled: u32,
    /// Stalled game-server update jobs the agent accounted for.
    pub update_jobs_reconciled: u32,
    /// Stalled game-server update jobs declared lost.
    pub update_jobs_lost: u32,
    /// Demo upload attempts deleted past the retention window.
    pub demo_upload_attempts_pruned: u64,
    /// Linked demos whose missing demo-derived lineup was built this pass.
    pub demo_lineups_backfilled: u32,
    /// Errors encountered (each already logged; the pass continues).
    pub errors: u32,
}

/// Run one pass of the automation. `sweep_evidence` gates the slower
/// evidence sweep so the loop can run it on its own cadence.
pub async fn run_lifecycle_pass(
    state: &AppState,
    cfg: &LifecycleConfig,
    sweep_evidence: bool,
) -> LifecyclePassSummary {
    let mut summary = LifecyclePassSummary::default();
    let now = Utc::now();

    // ------------------------------------------------------------------
    // 1 + 2: open check-in windows, auto-create veto sessions
    // ------------------------------------------------------------------
    match state
        .tournament_match_repo
        .list_scheduled_due(now + cfg.check_in_lead, cfg.batch_limit)
        .await
    {
        Ok(due) => {
            for match_ in due {
                open_check_in_window(state, cfg, &match_, &mut summary).await;
            }
        }
        Err(e) => {
            error!(error = %e, "lifecycle: list_scheduled_due failed");
            summary.errors += 1;
        }
    }

    // ------------------------------------------------------------------
    // 2b: repair partially-opened check-in windows
    //
    // A match left in `checking_in` with a NULL check_in_deadline (the
    // status write landed, the deadline write did not) is invisible to
    // list_scheduled_due AND list_checkin_expired. Stamp the missing
    // deadline so the no-show pass can see it again.
    // ------------------------------------------------------------------
    match state
        .tournament_match_repo
        .list_checkin_missing_deadline(cfg.batch_limit)
        .await
    {
        Ok(stranded) => {
            for match_ in stranded {
                repair_check_in_deadline(state, cfg, &match_, &mut summary).await;
            }
        }
        Err(e) => {
            error!(error = %e, "lifecycle: list_checkin_missing_deadline failed");
            summary.errors += 1;
        }
    }

    // ------------------------------------------------------------------
    // 3: process check-in timeouts (no-shows)
    // ------------------------------------------------------------------
    match state
        .tournament_match_repo
        .list_checkin_expired(now, cfg.batch_limit)
        .await
    {
        Ok(expired) => {
            for match_ in expired {
                process_check_in_timeout(state, &match_, &mut summary).await;
            }
        }
        Err(e) => {
            error!(error = %e, "lifecycle: list_checkin_expired failed");
            summary.errors += 1;
        }
    }

    // ------------------------------------------------------------------
    // 3b: expire dead schedule proposals
    //
    // `SchedulingService::expire_proposals` existed with NO caller
    // (Discord-design §9.2), so a proposal whose deadline passed sat
    // `pending` forever — still rendered as the match's active proposal,
    // still blocking a new one (`canPropose` keys off "no active
    // proposal"), and still listed as a to-do. Exactly the shape of the
    // other sweep phases.
    // ------------------------------------------------------------------
    match state.scheduling_service.expire_proposals().await {
        Ok(expired) => {
            summary.proposals_expired = u32::try_from(expired.len()).unwrap_or(u32::MAX);
            for proposal in &expired {
                state
                    .notifier
                    .emit(NotificationEvent::ProposalExpired {
                        match_id: proposal.match_id,
                        proposal_id: proposal.id,
                        proposed_by: proposal.proposed_by_registration_id,
                    })
                    .await;
            }
        }
        Err(e) => {
            error!(error = %e, "lifecycle: expire_proposals failed");
            summary.errors += 1;
        }
    }

    // ------------------------------------------------------------------
    // 4: auto-confirm overdue result claims + run their completion sagas
    // ------------------------------------------------------------------
    process_overdue_result_claims(state, &mut summary).await;

    // ------------------------------------------------------------------
    // 5: re-drive failed / stuck match-completion sagas
    // ------------------------------------------------------------------
    redrive_stuck_completion_sagas(state, cfg, now, &mut summary).await;

    // ------------------------------------------------------------------
    // 5b: settle stages whose results are all in but were never settled
    // ------------------------------------------------------------------
    settle_finished_stages(state, cfg, now, &mut summary).await;

    // ------------------------------------------------------------------
    // 5c: notifications — remind sides that have not checked in, and drop
    // old notifications (hourly; the pass runs every 30 s)
    // ------------------------------------------------------------------
    state.notifier.remind_check_ins().await;
    if notification_sweep_due(now) {
        state.notifier.sweep().await;
    }

    // ------------------------------------------------------------------
    // 6: evidence hygiene (slower cadence)
    // ------------------------------------------------------------------
    if sweep_evidence {
        match state.evidence_service.process_expired().await {
            Ok(expired) => {
                for _ in &expired {
                    crate::observability::record_evidence("any", "expired");
                }
                summary.evidence_expired = u32::try_from(expired.len()).unwrap_or(u32::MAX);
            }
            Err(e) => {
                error!(error = %e, "lifecycle: evidence expiry sweep failed");
                summary.errors += 1;
            }
        }
        match state
            .evidence_service
            .cleanup_stale_pending(cfg.evidence_stale_max_age)
            .await
        {
            Ok(cleaned) => {
                summary.evidence_stale_cleaned = u32::try_from(cleaned.len()).unwrap_or(u32::MAX);
            }
            Err(e) => {
                error!(error = %e, "lifecycle: stale-pending evidence sweep failed");
                summary.errors += 1;
            }
        }
    }

    // ------------------------------------------------------------------
    // 7: game-server reservations — allocate queued, retry stuck loads,
    //    reconcile silent matches (§6.6)
    // ------------------------------------------------------------------
    let reservation_summary = crate::game_server_flow::run_reservation_pass(state).await;
    summary.reservations_allocated = reservation_summary.allocated;
    summary.reservations_reconciled =
        reservation_summary.load_retried + reservation_summary.reconciled;
    summary.errors += reservation_summary.errors;

    // ------------------------------------------------------------------
    // 7a: game-server update jobs gone silent for 20 minutes — ask the
    //     agent, else declare them lost (which also returns the server
    //     to allocation)
    // ------------------------------------------------------------------
    let update_summary = state.game_server_updates.run_lost_job_pass().await;
    summary.update_jobs_reconciled = update_summary.reconciled;
    summary.update_jobs_lost = update_summary.lost;
    summary.errors += update_summary.errors;

    // ------------------------------------------------------------------
    // 7b: veto turn timeouts — auto-act for absent players. Warnings have
    //     always broadcast; this finally wires the enforcement so a
    //     stalled veto (PUGs especially: strangers, no captains to chase)
    //     advances with a random pick/ban instead of wedging forever.
    // ------------------------------------------------------------------
    process_veto_timeouts(state, &mut summary).await;

    // ------------------------------------------------------------------
    // 7a': veto setup that failed when the check-in window opened
    // ------------------------------------------------------------------
    repair_missing_veto_setup(state, cfg, &mut summary).await;

    // ------------------------------------------------------------------
    // 7b': veto sessions stalled on a step nobody will take (see fn doc)
    // ------------------------------------------------------------------
    advance_stalled_veto_sessions(state, cfg, now, &mut summary).await;

    // ------------------------------------------------------------------
    // 7c: PUG sweeper — expire stale gathering lobbies, cancel
    //     materialized pugs that never went live (also releases their
    //     server reservations).
    // ------------------------------------------------------------------
    crate::pug_flow::sweep_pugs(state).await;

    // ------------------------------------------------------------------
    // 8: game servers with stale agent heartbeats → offline (§6.7)
    // ------------------------------------------------------------------
    match state.game_server_registry.sweep_stale(now).await {
        Ok(transitioned) => {
            summary.game_servers_marked_offline =
                u32::try_from(transitioned.len()).unwrap_or(u32::MAX);
        }
        Err(e) => {
            error!(error = %e, "lifecycle: game-server staleness sweep failed");
            summary.errors += 1;
        }
    }

    // ------------------------------------------------------------------
    // 9: demo upload attempt retention (demo-ingestion-admin-design §4.1).
    //    An index-backed DELETE that is a no-op on almost every pass.
    // ------------------------------------------------------------------
    {
        use portal_domain::entities::demo_upload::DEMO_UPLOAD_RETENTION_DAYS;
        use portal_domain::repositories::DemoUploadAttemptRepository as _;
        let cutoff = now - ChronoDuration::days(DEMO_UPLOAD_RETENTION_DAYS);
        match state.demo_upload_attempt_repo.prune(cutoff).await {
            Ok(pruned) => {
                if pruned > 0 {
                    info!(pruned, "lifecycle: old demo upload attempts pruned");
                }
                summary.demo_upload_attempts_pruned = pruned;
            }
            Err(e) => {
                error!(error = %e, "lifecycle: demo upload attempt prune failed");
                summary.errors += 1;
            }
        }
    }

    // ------------------------------------------------------------------
    // 10: demo lineup backfill. A linked demo whose players resolved but
    //     whose match has no demo-derived lineup for that map (demos parsed
    //     before lineups were built for every season, or a build that
    //     failed) gets one. One indexed query; a no-op on almost every pass.
    // ------------------------------------------------------------------
    match state
        .demo_service
        .backfill_demo_lineups(DEMO_LINEUP_BACKFILL_BATCH)
        .await
    {
        Ok(done) => {
            summary.demo_lineups_backfilled = u32::try_from(done).unwrap_or(u32::MAX);
        }
        Err(e) => {
            error!(error = %e, "lifecycle: demo lineup backfill failed");
            summary.errors += 1;
        }
    }

    summary
}

/// Linked demos given a missing demo-derived lineup per lifecycle pass.
const DEMO_LINEUP_BACKFILL_BATCH: i64 = 20;

/// Transition one due match into its check-in window, stamp the deadline,
/// and set up the veto session when the tournament configures one.
async fn open_check_in_window(
    state: &AppState,
    cfg: &LifecycleConfig,
    match_: &TournamentMatch,
    summary: &mut LifecyclePassSummary,
) {
    let match_id = match_.id;

    // Order matters. The deadline is stamped BEFORE the status transition so
    // a crash (or a failure) between the two writes leaves the match in
    // `scheduled` — still visible to `list_scheduled_due`, so the next pass
    // simply redoes both writes. The old order left the match in
    // `checking_in` with a NULL deadline, which is invisible to
    // `list_scheduled_due` (status != 'scheduled') AND to
    // `list_checkin_expired` (deadline IS NULL): stranded forever. A
    // `scheduled` match carrying an early deadline is harmless — both
    // sweeps key off `status`, and the value is re-stamped on the retry.
    //
    let deadline = check_in_deadline_for(cfg, match_.scheduled_at);
    if let Err(e) = state
        .tournament_match_repo
        .set_check_in_deadline(match_id, deadline)
        .await
    {
        error!(%match_id, error = %e, "lifecycle: failed to set check-in deadline");
        summary.errors += 1;
        return;
    }

    if let Err(e) = state
        .match_lifecycle_service
        .transition(
            match_id,
            TournamentMatchStatus::CheckingIn,
            TransitionTrigger::System {
                job_name: "open_check_in_window".to_string(),
            },
            Some("Check-in window opened".to_string()),
        )
        .await
    {
        error!(%match_id, error = %e, "lifecycle: failed to open check-in window");
        summary.errors += 1;
        return;
    }

    summary.check_in_windows_opened += 1;
    info!(%match_id, "lifecycle: check-in window opened");
    state
        .notifier
        .emit(NotificationEvent::CheckinOpen { match_id, deadline })
        .await;

    match ensure_veto_session(state, match_).await {
        Ok(true) => summary.veto_sessions_created += 1,
        Ok(false) => {}
        Err(e) => {
            error!(%match_id, error = %e, "lifecycle: veto session setup failed");
            summary.errors += 1;
        }
    }
}

/// When a check-in window opening now should close.
///
/// Normally the grace period after the scheduled time. A window never lasts
/// less than a full lead plus grace from the moment it opens, though: a
/// match given a time that is minutes away, or already past, would otherwise
/// leave both teams a few minutes to notice before a no-show forfeit.
pub(crate) fn check_in_deadline_for(
    cfg: &LifecycleConfig,
    scheduled_at: Option<chrono::DateTime<Utc>>,
) -> chrono::DateTime<Utc> {
    let full_window = Utc::now() + cfg.check_in_lead + cfg.check_in_grace;
    scheduled_at.map_or(full_window, |s| (s + cfg.check_in_grace).max(full_window))
}

/// Stamp a check-in deadline on a match stranded in `checking_in` without
/// one, so the no-show pass can pick it up again. Idempotent: once the
/// deadline is set the match no longer matches the repair query.
async fn repair_check_in_deadline(
    state: &AppState,
    cfg: &LifecycleConfig,
    match_: &TournamentMatch,
    summary: &mut LifecyclePassSummary,
) {
    let match_id = match_.id;
    match state
        .tournament_match_repo
        .set_check_in_deadline(match_id, check_in_deadline_for(cfg, match_.scheduled_at))
        .await
    {
        Ok(_) => {
            summary.check_in_deadlines_repaired += 1;
            warn!(%match_id, "lifecycle: repaired check-in window with missing deadline");
        }
        Err(e) => {
            error!(%match_id, error = %e, "lifecycle: failed to repair check-in deadline");
            summary.errors += 1;
        }
    }
}

/// Pre-create a veto session for the match if (a) the tournament (or the
/// match's stage) configures a map-veto format and (b) no session exists yet.
/// Returns whether a session was created.
///
/// Create only. The session used to be started and coin-flipped here too,
/// which put a 30-second turn clock on a veto fifteen minutes before kick-off
/// while neither captain had checked in; the timeout pass then banned for
/// both of them. Starting is the pick/ban transition's job
/// (`handlers::tournaments::auto_create_veto_session`, once both sides are
/// in) with `advance_stalled_veto_sessions` below as the fallback.
///
/// The configured id gates creation, but standard `boN` ids are re-keyed to
/// the *match's* best-of — with per-round formats a tournament-wide bo1
/// default must not run a bo1 veto on the bo3 final.
pub(crate) async fn ensure_veto_session(
    state: &AppState,
    match_: &TournamentMatch,
) -> Result<bool, DomainError> {
    let tournament = state
        .tournament_service
        .get_tournament(match_.tournament_id)
        .await?;

    if match_.participant1_registration_id.is_none()
        || match_.participant2_registration_id.is_none()
    {
        return Ok(false);
    }

    let stage_veto_override = state
        .tournament_service
        .get_stage(match_.stage_id)
        .await?
        .and_then(|s| s.map_veto_format);
    let Some(format) = resolve_match_veto_format(
        stage_veto_override.as_deref(),
        tournament.default_map_veto_format.as_deref(),
        match_.match_format,
        &state.plugin_manager,
    )
    .map_err(|e| DomainError::Internal(format!("unresolvable veto format: {e:?}")))?
    else {
        return Ok(false);
    };

    // Map pool: tournament/stage-effective pool, else the game default.
    let map_pool = if let Ok(Some(pool)) = state
        .tournament_map_pool_repo
        .get_effective(match_.tournament_id, Some(match_.stage_id))
        .await
    {
        pool.maps
    } else if let Ok(Some(game)) = state
        .game_repo
        .find_by_id(tournament.game_id.as_uuid())
        .await
    {
        crate::handlers::games::extract_map_pool(&game)
    } else {
        Vec::new()
    };

    let plugin_id = state
        .game_repo
        .find_by_id(tournament.game_id.as_uuid())
        .await
        .ok()
        .flatten()
        .map(|g| g.plugin_id)
        .unwrap_or_default();
    let side_mode = resolve_side_selection_mode(&tournament, &plugin_id, &state.plugin_manager);

    let session = match state
        .veto_service
        .create_session(
            match_.id,
            &format,
            map_pool,
            Some(
                portal_domain::services::tournament::turn_timeout_from_settings(
                    &tournament.settings,
                ),
            ),
            side_mode,
        )
        .await
    {
        Ok(session) => session,
        // Someone (admin, participant) already created one — that's fine.
        Err(DomainError::Conflict(_)) => return Ok(false),
        Err(e) => return Err(e),
    };

    info!(match_id = %match_.id, session_id = %session.id,
        "lifecycle: veto session pre-created; starts when both sides check in");
    Ok(true)
}

/// Retry veto setup for matches in check-in that should be veto-gated.
///
/// `ensure_veto_session` ran once, when the window opened, and a failure was
/// only logged: `veto_required` stayed false and, once both teams checked
/// in, the match skipped the veto and went straight to `in_progress`. This
/// re-tries it each pass. A session that exists while the flag is still
/// false (the flag write failed after the session was created) gets the
/// flag. Matches whose tournament has no veto are a cheap no-op.
async fn repair_missing_veto_setup(
    state: &AppState,
    cfg: &LifecycleConfig,
    summary: &mut LifecyclePassSummary,
) {
    let matches = match state
        .tournament_match_repo
        .list_checking_in_without_veto(cfg.batch_limit)
        .await
    {
        Ok(m) => m,
        Err(e) => {
            error!(error = %e, "lifecycle: list_checking_in_without_veto failed");
            summary.errors += 1;
            return;
        }
    };
    for match_ in matches {
        if state
            .veto_service
            .get_session_state(match_.id)
            .await
            .is_ok()
        {
            match state
                .tournament_match_repo
                .set_veto_required(match_.id, true)
                .await
            {
                Ok(_) => {
                    summary.veto_sessions_created += 1;
                    warn!(match_id = %match_.id,
                        "lifecycle: veto session existed without the veto flag; flag set");
                }
                Err(e) => {
                    error!(match_id = %match_.id, error = %e,
                        "lifecycle: could not set the veto flag");
                    summary.errors += 1;
                }
            }
            continue;
        }
        match ensure_veto_session(state, &match_).await {
            Ok(true) => {
                summary.veto_sessions_created += 1;
                warn!(match_id = %match_.id,
                    "lifecycle: veto session set up on retry after the window opened");
            }
            Ok(false) => {}
            Err(e) => {
                error!(match_id = %match_.id, error = %e,
                    "lifecycle: veto setup retry failed");
                summary.errors += 1;
            }
        }
    }
}

/// Veto sessions waiting on a step nobody will take.
///
/// * A `pending` session whose match is already in `pick_ban` — the admin
///   override path, or the check-in hook failed — is started.
/// * A `coin_flip` session untouched for longer than the grace is flipped:
///   fair 50/50, winner picks first. Nothing else flips a coin once both
///   captains are in.
async fn advance_stalled_veto_sessions(
    state: &AppState,
    cfg: &LifecycleConfig,
    now: chrono::DateTime<Utc>,
    summary: &mut LifecyclePassSummary,
) {
    use portal_domain::entities::veto::VetoStatus;

    match state
        .veto_service
        .find_sessions_by_status(VetoStatus::Pending)
        .await
    {
        Ok(pending) => {
            for session in pending {
                let Ok(Some(match_)) = state
                    .tournament_match_repo
                    .find_by_id(session.match_id)
                    .await
                else {
                    continue;
                };
                if match_.status != TournamentMatchStatus::PickBan {
                    continue;
                }
                match state.veto_service.start_session(session.id).await {
                    Ok(started) => {
                        summary.veto_sessions_started += 1;
                        info!(match_id = %match_.id, session_id = %session.id,
                            "lifecycle: started veto session of a match already in pick_ban");
                        // Sockets already in the lobby learn of the start
                        // here; with both teams connected the coin is
                        // flipped now rather than after the grace.
                        if let Some(lobby) = state.veto_lobby_manager.get_lobby(&match_.id) {
                            crate::handlers::veto_ws::broadcast_session_state(&lobby, started);
                            if let Some(session_id) = crate::handlers::veto_ws::try_auto_coin_flip(
                                &state.veto_service,
                                &state.tournament_match_repo,
                                match_.id,
                                &lobby,
                            )
                            .await
                            {
                                state
                                    .notifier
                                    .emit(NotificationEvent::VetoStarted {
                                        match_id: match_.id,
                                        session_id,
                                    })
                                    .await;
                            }
                        }
                    }
                    Err(e) => {
                        error!(session_id = %session.id, error = %e, "lifecycle: veto start failed");
                        summary.errors += 1;
                    }
                }
            }
        }
        Err(e) => {
            error!(error = %e, "lifecycle: pending veto scan failed");
            summary.errors += 1;
        }
    }

    match state
        .veto_service
        .find_sessions_by_status(VetoStatus::CoinFlip)
        .await
    {
        Ok(flipping) => {
            for session in flipping {
                let started = session.started_at.unwrap_or(session.updated_at);
                if now - started < cfg.veto_coin_flip_grace {
                    continue;
                }
                let Ok(Some(match_)) = state
                    .tournament_match_repo
                    .find_by_id(session.match_id)
                    .await
                else {
                    continue;
                };
                if match_.status.is_terminal() {
                    continue;
                }
                let (Some(p1), Some(p2)) = (
                    match_.participant1_registration_id,
                    match_.participant2_registration_id,
                ) else {
                    continue;
                };
                let winner = if rand::rng().random_bool(0.5) { p1 } else { p2 };
                match state
                    .veto_service
                    .record_coin_flip(session.id, winner, true)
                    .await
                {
                    Ok(updated) => {
                        summary.veto_coin_flips_auto += 1;
                        info!(match_id = %match_.id, session_id = %session.id,
                            "lifecycle: coin flipped after grace; veto in progress");
                        state
                            .notifier
                            .emit(NotificationEvent::VetoStarted {
                                match_id: match_.id,
                                session_id: session.id,
                            })
                            .await;
                        // The first turn clock is now running: say so, or
                        // it expires before any page shows whose turn it is.
                        if let Some(lobby) = state.veto_lobby_manager.get_lobby(&match_.id) {
                            crate::handlers::veto_ws::broadcast_coin_flip(
                                &lobby, &match_, winner, updated,
                            );
                        }
                    }
                    Err(e) => {
                        error!(session_id = %session.id, error = %e, "lifecycle: auto coin flip failed");
                        summary.errors += 1;
                    }
                }
            }
        }
        Err(e) => {
            error!(error = %e, "lifecycle: coin-flip veto scan failed");
            summary.errors += 1;
        }
    }
}

/// Whether an hour has passed since the last notification retention sweep
/// (always true for the first pass after start).
fn notification_sweep_due(now: chrono::DateTime<Utc>) -> bool {
    use std::sync::atomic::{AtomicI64, Ordering};
    static LAST: AtomicI64 = AtomicI64::new(i64::MIN);
    let now_s = now.timestamp();
    let last = LAST.load(Ordering::Relaxed);
    if last != i64::MIN && now_s - last < 3600 {
        return false;
    }
    LAST.compare_exchange(last, now_s, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
}

/// Auto-confirm every pending result claim whose `auto_confirm_at`
/// deadline has passed, then execute the match-completion saga for each,
/// mirroring what the opponent-confirm endpoint does. Without this the
/// deadline stored on every claim (and returned to clients) was never
/// enforced and an ignored claim stalled its bracket forever.
async fn process_overdue_result_claims(state: &AppState, summary: &mut LifecyclePassSummary) {
    let confirmed = match state.result_service.process_auto_confirmations().await {
        Ok(confirmed) => confirmed,
        Err(e) => {
            error!(error = %e, "lifecycle: auto-confirm sweep failed");
            summary.errors += 1;
            return;
        }
    };

    for claim in confirmed {
        summary.claims_auto_confirmed += 1;
        info!(
            claim_id = %claim.id,
            match_id = %claim.match_id,
            "lifecycle: result claim auto-confirmed"
        );
        // The claim + match are already committed as confirmed/completed;
        // the saga advances the bracket (progression, standings, stats).
        // A failure here is retried implicitly: the match completion can
        // still be driven via the admin progression endpoints.
        if let Err(e) = run_completion_saga_for_claim(state, &claim).await {
            error!(
                claim_id = %claim.id,
                match_id = %claim.match_id,
                error = %e,
                "lifecycle: completion saga failed after auto-confirm"
            );
            summary.errors += 1;
        }
    }
}

/// Saga type re-driven by [`redrive_stuck_completion_sagas`].
const MATCH_COMPLETION_SAGA: &str = "match_completion";

/// Step whose completion means the (non-idempotent) standings deltas have
/// already been applied for this saga.
const STANDINGS_STEP: &str = "update_standings";

/// Re-drive `match_completion` sagas that are `failed`, or `running` past
/// `saga_stuck_after` (their owning process died mid-flight).
///
/// Why this is needed: the confirm handler executes the completion saga
/// *after* the claim-confirm transaction has committed. If the saga then
/// fails, the match is already `completed` but the winner was never
/// advanced — and the handler still returns 200 (`bracket_advanced:
/// false`). Nothing retried that, so the bracket stalled until an admin
/// noticed and drove the progression endpoints by hand.
///
/// Safety: the steps are re-runnable — `complete_match` skips an
/// already-completed match and `assign_participant` writes the same
/// participant into the same slot. The one non-idempotent step is
/// `update_standings` (`points = points + delta`), so any saga whose
/// history already records that step completing is skipped rather than
/// re-run. `retry_count` bounds the attempts at `max_retries`.
async fn redrive_stuck_completion_sagas(
    state: &AppState,
    cfg: &LifecycleConfig,
    now: chrono::DateTime<Utc>,
    summary: &mut LifecyclePassSummary,
) {
    let coordinator = SagaCoordinator::new(Arc::new(PgSagaExecutionRepository::new(
        state.db_pool.clone(),
    )));

    let candidates = match coordinator
        .find_retryable(
            MATCH_COMPLETION_SAGA,
            now - cfg.saga_stuck_after,
            cfg.batch_limit,
        )
        .await
    {
        Ok(candidates) => candidates,
        Err(e) => {
            error!(error = %e, "lifecycle: find_retryable sagas failed");
            summary.errors += 1;
            return;
        }
    };

    for mut execution in candidates {
        let saga_id = execution.id;

        let input =
            match serde_json::from_value::<MatchCompletionInput>(execution.input_data.clone()) {
                Ok(input) => MatchCompletionInput {
                    // A fresh execution record tracks the re-drive; the old
                    // row stays as the audit trail of the failure.
                    saga_id: None,
                    ..input
                },
                Err(e) => {
                    // Cannot raise a stall review without the claim/captains
                    // the input carries; the error log is the only trace.
                    // (Rare by construction: the row was written by our own
                    // serializer.)
                    error!(%saga_id, error = %e, "lifecycle: unreadable saga input, retiring");
                    if let Err(e) = coordinator.record_retry(&mut execution, true).await {
                        error!(%saga_id, error = %e, "lifecycle: failed to retire saga");
                    }
                    summary.errors += 1;
                    continue;
                }
            };

        // Never re-run a saga that already applied its standings deltas.
        // Burn its remaining retries so it stops being a candidate, and
        // leave it for the admin progression endpoints. Note the step also
        // "completes" as `not_applicable` on elimination brackets — that
        // wrote nothing, so only `standings_updated: true` blocks a
        // re-drive.
        if execution.step_history.iter().any(|s| {
            s.name == STANDINGS_STEP
                && s.status == StepStatus::Completed
                && s.output
                    .as_ref()
                    .and_then(|o| o.get("standings_updated"))
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
        }) {
            warn!(
                %saga_id,
                "lifecycle: skipping saga re-drive — standings already applied"
            );
            raise_progression_stall(state, &input, saga_id).await;
            if let Err(e) = coordinator.record_retry(&mut execution, true).await {
                error!(%saga_id, error = %e, "lifecycle: failed to retire saga");
                summary.errors += 1;
            }
            continue;
        }

        // The result this saga carries was reverted or changed since it
        // failed: re-driving it would re-complete the match with the old
        // result. Retire it — nothing is owed.
        match state
            .match_completion_saga
            .result_still_stands(&input)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                info!(
                    %saga_id,
                    match_id = %input.match_id,
                    "lifecycle: retiring completion saga whose result no longer stands"
                );
                if let Err(e) = coordinator.record_retry(&mut execution, true).await {
                    error!(%saga_id, error = %e, "lifecycle: failed to retire saga");
                    summary.errors += 1;
                }
                continue;
            }
            Err(DomainError::TournamentMatchNotFound(_)) => {
                // The match is gone: there is nothing left to complete.
                warn!(
                    %saga_id,
                    match_id = %input.match_id,
                    "lifecycle: retiring completion saga whose match no longer exists"
                );
                if let Err(e) = coordinator.record_retry(&mut execution, true).await {
                    error!(%saga_id, error = %e, "lifecycle: failed to retire saga");
                }
                summary.errors += 1;
                continue;
            }
            Err(e) => {
                // Count it as an attempt, so a saga whose check keeps failing
                // runs out of retries instead of being picked up — ahead of
                // the others in the batch — on every pass.
                warn!(%saga_id, error = %e, "lifecycle: could not check saga's match");
                summary.errors += 1;
                if let Err(e) = coordinator.record_retry(&mut execution, false).await {
                    error!(%saga_id, error = %e, "lifecycle: failed to bump saga retry count");
                }
                if execution.retry_count >= execution.max_retries {
                    raise_progression_stall(state, &input, saga_id).await;
                }
                continue;
            }
        }

        let match_id = input.match_id;

        // Every re-drive runs a fresh saga row, with a fresh retry budget of
        // its own, so a step that keeps failing used to grow a new row on
        // every pass. Stop at a fixed number of attempts per match and hand
        // it to an admin instead.
        match coordinator
            .count_for_match(MATCH_COMPLETION_SAGA, match_id)
            .await
        {
            Ok(attempts) if attempts >= MAX_COMPLETION_ATTEMPTS => {
                warn!(%saga_id, %match_id, attempts,
                    "lifecycle: giving up on a completion saga that keeps failing");
                raise_progression_stall(state, &input, saga_id).await;
                if let Err(e) = coordinator.record_retry(&mut execution, true).await {
                    error!(%saga_id, error = %e, "lifecycle: failed to retire saga");
                    summary.errors += 1;
                }
                continue;
            }
            Ok(_) => {}
            Err(e) => {
                warn!(%saga_id, error = %e, "lifecycle: could not count saga attempts");
            }
        }

        let saga_result = state
            .match_completion_saga
            .execute_completion(input.clone())
            .await;
        crate::observability::record_saga("match-completion", &saga_result);
        match saga_result {
            Ok(result) if result.is_paused() => {
                // Waiting on a result review — not our problem to retry.
                info!(%saga_id, %match_id, "lifecycle: saga re-drive paused for review");
                if let Err(e) = coordinator.record_retry(&mut execution, true).await {
                    error!(%saga_id, error = %e, "lifecycle: failed to retire saga");
                    summary.errors += 1;
                }
            }
            Ok(_) => {
                summary.sagas_redriven += 1;
                info!(%saga_id, %match_id, "lifecycle: completion saga re-driven");
                if let Err(e) = coordinator.record_retry(&mut execution, true).await {
                    error!(%saga_id, error = %e, "lifecycle: failed to retire saga");
                    summary.errors += 1;
                }
            }
            Err(e) => {
                warn!(%saga_id, %match_id, error = %e, "lifecycle: saga re-drive failed");
                summary.errors += 1;
                if let Err(e) = coordinator.record_retry(&mut execution, false).await {
                    error!(%saga_id, error = %e, "lifecycle: failed to bump saga retry count");
                }
                // That bump may have been the last retry — after it, this
                // row never re-enters find_retryable, so the give-up must
                // be operator-visible (P-180).
                if execution.retry_count >= execution.max_retries {
                    raise_progression_stall(state, &input, saga_id).await;
                }
            }
        }
    }
}

/// Completion saga runs (the first plus re-drives) per match before the
/// re-drive pass gives up and raises a progression-stall review.
const MAX_COMPLETION_ATTEMPTS: i64 = 5;

/// How many times [`settle_finished_stages`] tries a stage that stays open
/// before leaving it alone until one of its matches changes.
const STAGE_SETTLEMENT_MAX_ATTEMPTS: i32 = 3;

/// Re-run settlement for stages that are finished on paper — every match
/// settled — but still open.
///
/// Why this is needed: only a full completion saga leaves a row for
/// [`redrive_stuck_completion_sagas`] to retry. The other ways a result
/// lands — a forfeit / no-show / withdrawal, a double forfeit, an admin
/// override, a dispute ruling — write the match and then settle
/// best-effort (`result_settlement`); if that settle failed, or the process
/// died before reaching it, nothing recorded that it was owed. When it was
/// the stage's last result, the groups never handed over to the playoffs
/// and no later result would ever come along to trigger it.
///
/// The work list is derived from the data rather than from a marker, so it
/// also covers the failure that could not have written one (the database
/// being the thing that failed). `saga_stuck_after` doubles as the idle
/// threshold: a stage whose advancement keeps failing is retried at that
/// cadence, not on every tick. Safe against a live settlement — stage
/// advancement is claimed with a compare-and-set, so only one of them
/// seeds the next stage.
async fn settle_finished_stages(
    state: &AppState,
    cfg: &LifecycleConfig,
    now: chrono::DateTime<Utc>,
    summary: &mut LifecyclePassSummary,
) {
    let stages = match state
        .tournament_stage_repo
        .list_settled_unfinished(
            now - cfg.saga_stuck_after,
            STAGE_SETTLEMENT_MAX_ATTEMPTS,
            cfg.batch_limit,
        )
        .await
    {
        Ok(stages) => stages,
        Err(e) => {
            error!(error = %e, "lifecycle: listing settled-but-unfinished stages failed");
            summary.errors += 1;
            return;
        }
    };

    for stage_id in stages {
        let result = state.match_completion_saga.rederive_stage(stage_id).await;
        crate::observability::record_saga("stage-settlement", &result);
        let advanced = match result {
            Ok(outcome) => {
                if outcome.stage_advanced {
                    summary.stages_advanced += 1;
                    info!(%stage_id, "lifecycle: advanced a finished stage");
                }
                outcome.stage_advanced
            }
            Err(e) => {
                warn!(%stage_id, error = %e, "lifecycle: settling a finished stage failed");
                summary.errors += 1;
                false
            }
        };
        if advanced {
            continue;
        }
        // Not advanced. If the stage is finished now (a terminal round robin
        // that was simply marked completed) there is nothing left to do;
        // otherwise count the attempt, so a stage that cannot be settled is
        // retried every `saga_stuck_after` a few times and then left alone
        // until one of its matches changes — instead of forever.
        match state.tournament_stage_repo.find_by_id(stage_id).await {
            Ok(Some(stage)) if stage.status == StageStatus::Completed => continue,
            Ok(_) => {}
            Err(e) => {
                error!(%stage_id, error = %e, "lifecycle: re-reading a stage failed");
            }
        }
        match state
            .tournament_stage_repo
            .record_settlement_attempt(stage_id)
            .await
        {
            Ok(attempts) if attempts >= STAGE_SETTLEMENT_MAX_ATTEMPTS => {
                summary.stages_stalled += 1;
                error!(
                    %stage_id,
                    attempts,
                    "lifecycle: stage has every match settled but cannot be advanced — \
                     giving up until its matches change; an admin needs to look at it \
                     (e.g. too few eligible finishers for the next stage)"
                );
            }
            Ok(_) => {}
            Err(e) => {
                error!(%stage_id, error = %e, "lifecycle: failed to record a settlement attempt");
            }
        }
    }
}

/// P-180: a completion saga leaving the retry pool with bracket progression
/// possibly half-applied must be operator-visible, not a log line — the old
/// `compensate()` stamped such rows "compensated" having undone nothing,
/// and the bracket sat stalled until someone happened to look. Raises a
/// `progression_stalled` review in the admin queue (idempotent per match).
///
/// Completions with no result claim (forfeit-driven) cannot carry a review
/// row — `result_reviews.result_claim_id` is NOT NULL — so those still only
/// log, at error level.
async fn raise_progression_stall(
    state: &AppState,
    input: &MatchCompletionInput,
    saga_id: portal_core::SagaId,
) {
    let Some(claim_id) = input.result_claim_id else {
        error!(
            %saga_id,
            match_id = %input.match_id,
            "lifecycle: completion saga permanently failed with no result claim — \
             bracket may be stalled; verify via admin match tools"
        );
        return;
    };
    match state
        .result_review_service
        .create_for_progression_stall(
            claim_id,
            input.match_id,
            input.winner_registration_id,
            input.loser_registration_id,
        )
        .await
    {
        Ok(Some(review)) => warn!(
            %saga_id,
            review_id = %review.id,
            match_id = %input.match_id,
            "lifecycle: raised progression-stall review"
        ),
        Ok(None) => {}
        Err(e) => error!(
            %saga_id,
            error = %e,
            match_id = %input.match_id,
            "lifecycle: failed to raise progression-stall review"
        ),
    }
}

/// Build the completion-saga input for a confirmed claim and execute it —
/// the same derivation the confirm handler performs.
async fn run_completion_saga_for_claim(
    state: &AppState,
    claim: &ResultClaim,
) -> Result<(), DomainError> {
    let match_ = state
        .tournament_match_repo
        .find_by_id(claim.match_id)
        .await?
        .ok_or(DomainError::TournamentMatchNotFound(claim.match_id))?;

    let winner = claim.claimed_winner_registration_id;
    let loser = if match_.participant1_registration_id == Some(winner) {
        match_.participant2_registration_id
    } else {
        match_.participant1_registration_id
    }
    .ok_or_else(|| DomainError::InvalidState("Loser participant not found on match".to_string()))?;

    let (winner_score, loser_score) = if match_.participant1_registration_id == Some(winner) {
        (
            claim.claimed_participant1_score,
            claim.claimed_participant2_score,
        )
    } else {
        (
            claim.claimed_participant2_score,
            claim.claimed_participant1_score,
        )
    };

    let saga_result = state
        .match_completion_saga
        .execute_completion(MatchCompletionInput {
            match_id: claim.match_id,
            winner_registration_id: winner,
            loser_registration_id: loser,
            winner_score,
            loser_score,
            is_forfeit: false,
            saga_id: None,
            result_claim_id: Some(claim.id),
        })
        .await;
    state
        .notifier
        .emit(NotificationEvent::ResultFinal {
            match_id: claim.match_id,
        })
        .await;
    crate::observability::record_saga("match-completion", &saga_result);
    saga_result.map(|_| ())
}

/// Forfeit whichever side failed to check in before the deadline.
async fn process_check_in_timeout(
    state: &AppState,
    match_: &TournamentMatch,
    summary: &mut LifecyclePassSummary,
) {
    let match_id = match_.id;

    // Decide on the row as it is now, not as the expiry scan saw it: a team
    // that checks in between the scan and here must not be forfeited for a
    // check-in it has made, and a match that has moved on is not ours.
    let match_ = match state.tournament_match_repo.find_by_id(match_id).await {
        Ok(Some(fresh)) => fresh,
        Ok(None) => return,
        Err(e) => {
            error!(%match_id, error = %e, "lifecycle: check-in timeout re-read failed");
            summary.errors += 1;
            return;
        }
    };
    if match_.status != TournamentMatchStatus::CheckingIn {
        return;
    }
    let p1_in = match_.participant1_checked_in_at.is_some();
    let p2_in = match_.participant2_checked_in_at.is_some();

    let both_absent = !p1_in && !p2_in;
    let result = match (p1_in, p2_in) {
        (true, true) => {
            // Both checked in but the match is still in checking_in — the
            // auto-advance on check-in was interrupted. Nobody has a
            // check-in left to make, so finish the advance here; a pending
            // veto session is then started by the stalled-session pass.
            let next = if match_.veto_required {
                TournamentMatchStatus::PickBan
            } else {
                TournamentMatchStatus::InProgress
            };
            match state
                .match_lifecycle_service
                .transition(
                    match_id,
                    next,
                    TransitionTrigger::System {
                        job_name: "both_checked_in_repair".to_string(),
                    },
                    Some("Both participants checked in".to_string()),
                )
                .await
            {
                Ok(_) => {
                    warn!(%match_id, to = %next,
                        "lifecycle: advanced a match left in checking_in with both sides in");
                    if next == TournamentMatchStatus::InProgress {
                        let _ = state.server_assignment_tx.send(match_id);
                    }
                }
                Err(e) => {
                    error!(%match_id, error = %e,
                        "lifecycle: both checked in but the match could not be advanced");
                    summary.errors += 1;
                }
            }
            return;
        }
        (false, false) => state
            .forfeit_service
            .process_double_forfeit(
                match_id,
                Some("Neither participant checked in before the deadline".to_string()),
                ForfeitTrigger::System {
                    reason: "check_in_timeout".to_string(),
                },
            )
            .await
            .map(|_| {
                summary.double_forfeits += 1;
            }),
        (checked_1, _) => {
            let no_show = if checked_1 {
                match_.participant2_registration_id
            } else {
                match_.participant1_registration_id
            };
            match no_show {
                Some(reg) => state
                    .forfeit_service
                    .process_no_show(match_id, reg)
                    .await
                    .map(|_| {
                        summary.no_shows_forfeited += 1;
                    }),
                None => return,
            }
        }
    };

    match result {
        Ok(()) => {
            info!(%match_id, "lifecycle: check-in timeout processed");
            // The forfeit service writes the status itself; record the step
            // in the match's history like any other transition.
            let (to, reason) = if both_absent {
                (
                    TournamentMatchStatus::Cancelled,
                    "Neither team checked in before the deadline",
                )
            } else {
                (
                    TournamentMatchStatus::Forfeit,
                    "A team did not check in before the deadline",
                )
            };
            if let Err(e) = state
                .match_lifecycle_service
                .record_transition(
                    match_id,
                    TournamentMatchStatus::CheckingIn,
                    to,
                    TransitionTrigger::System {
                        job_name: "check_in_timeout".to_string(),
                    },
                    Some(reason.to_string()),
                )
                .await
            {
                warn!(%match_id, error = %e, "lifecycle: could not log the no-show");
            }
            // The no-show is a decided result (a double no-show a cancelled
            // match): settle it so the walkover winner advances / scores and
            // a group whose last match this was moves on to the playoffs.
            crate::result_settlement::settle(&state.match_completion_saga, match_id).await;
            state
                .notifier
                .emit(NotificationEvent::ResultFinal { match_id })
                .await;
        }
        Err(e) => {
            error!(%match_id, error = %e, "lifecycle: check-in timeout processing failed");
            summary.errors += 1;
        }
    }
}

/// Give every check-in window that has already run out a fresh grace period.
///
/// Called once at process start. The first lifecycle pass runs immediately,
/// and without this a deploy or crash that spanned a check-in deadline
/// forfeited (or double-forfeited, which is permanent) teams that had no
/// site to check in on. Returns how many deadlines were pushed back.
pub async fn extend_check_in_deadlines_after_restart(
    state: &AppState,
    cfg: &LifecycleConfig,
) -> u32 {
    let now = Utc::now();
    let expired = match state
        .tournament_match_repo
        .list_checkin_expired(now, cfg.batch_limit)
        .await
    {
        Ok(expired) => expired,
        Err(e) => {
            error!(error = %e, "lifecycle: startup check-in deadline scan failed");
            return 0;
        }
    };
    let mut extended = 0;
    for match_ in expired {
        match state
            .tournament_match_repo
            .set_check_in_deadline(match_.id, now + cfg.check_in_grace)
            .await
        {
            Ok(_) => {
                extended += 1;
                warn!(match_id = %match_.id,
                    "lifecycle: check-in deadline passed while the API was down; extended");
            }
            Err(e) => {
                error!(match_id = %match_.id, error = %e,
                    "lifecycle: could not extend a check-in deadline at startup");
            }
        }
    }
    extended
}

/// Spawn the automation loop. Mirrors `spawn_timeout_warning_task`: interval
/// ticks do the work, `shutdown.notified()` ends the loop, per-tick errors
/// are logged and swallowed so the loop survives.
pub fn spawn_lifecycle_task(state: AppState, shutdown: Arc<Notify>) -> JoinHandle<()> {
    let cfg = LifecycleConfig::from_env();
    tokio::spawn(async move {
        info!(
            interval_secs = cfg.tick_interval.as_secs(),
            "lifecycle automation task started"
        );
        let mut tick = interval(cfg.tick_interval);
        let mut tick_count: u32 = 0;
        // Before the first pass: teams cannot check in while the API is
        // down, so a deadline that ran out during the outage is not theirs
        // to answer for.
        extend_check_in_deadlines_after_restart(&state, &cfg).await;
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    tick_count = tick_count.wrapping_add(1);
                    let sweep = tick_count.is_multiple_of(cfg.evidence_sweep_every);
                    let summary = run_lifecycle_pass(&state, &cfg, sweep).await;
                    if summary != LifecyclePassSummary::default() {
                        info!(?summary, "lifecycle pass");
                    }
                }
                () = shutdown.notified() => {
                    info!("lifecycle automation task shutting down");
                    return;
                }
            }
        }
    })
}

/// Auto-act every veto turn whose deadline has passed.
///
/// Runs on the lifecycle tick and, so a 30-second turn does not last up to
/// a minute, every couple of seconds from the veto warning task. The two
/// may overlap: the session cursor guard lets only one auto-action land.
pub async fn process_veto_timeouts(state: &AppState, summary: &mut LifecyclePassSummary) {
    match state.veto_service.find_timed_out_sessions().await {
        Ok(sessions) => {
            for session in sessions {
                process_veto_timeout(state, &session, summary).await;
            }
        }
        Err(e) => {
            error!(error = %e, "lifecycle: timed-out veto scan failed");
            summary.errors += 1;
        }
    }
}

/// Auto-act a timed-out veto turn and broadcast the result, mirroring the
/// REST action handler's completion behavior (WS frames + server
/// assignment trigger).
async fn process_veto_timeout(
    state: &AppState,
    session: &portal_domain::entities::VetoSession,
    summary: &mut LifecyclePassSummary,
) {
    use crate::dto::responses::veto::{VetoActionResponse, VetoSessionResponse};
    use crate::websocket::messages::{LobbyBroadcast, VetoActionBroadcast, VetoCompleteBroadcast};

    // A timed-out session whose match is already dead must be cancelled,
    // not auto-acted (review M2): nothing else cancels veto sessions, so
    // without this guard the pass would random-pick through the session of
    // a cancelled match and even fire server assignment at the end.
    match state
        .tournament_match_repo
        .find_by_id(session.match_id)
        .await
    {
        // A match still in its check-in window has no live veto: the session
        // is pre-created but must not be timed out before both sides are in.
        Ok(Some(match_)) if match_.status == TournamentMatchStatus::CheckingIn => return,
        Ok(Some(match_)) if match_.status.is_terminal() => {
            if let Err(e) = state
                .veto_service
                .cancel_session_for_match(session.match_id)
                .await
            {
                tracing::warn!(session_id = %session.id, error = %e,
                    "failed to cancel veto session of terminal match");
            }
            return;
        }
        Ok(Some(_)) => {}
        Ok(None) | Err(_) => return,
    }

    let result = match state.veto_service.process_timeout(session.id).await {
        Ok(r) => r,
        Err(e) => {
            // Raced a player action / already advanced: not an error.
            tracing::debug!(session_id = %session.id, error = %e, "veto timeout skipped");
            return;
        }
    };
    tracing::info!(session_id = %session.id, match_id = %session.match_id,
        map = %result.action.map_id, "veto turn timed out; auto-action performed");
    summary.veto_timeouts_processed += 1;

    if let Some(lobby) = state.veto_lobby_manager.get_lobby(&session.match_id) {
        if result.veto_complete {
            lobby.broadcast(LobbyBroadcast::VetoComplete(VetoCompleteBroadcast {
                session: VetoSessionResponse::from(result.session.clone()),
                selected_maps: result.session.selected_maps.clone(),
            }));
        } else {
            lobby.broadcast(LobbyBroadcast::VetoActionPerformed(Box::new(
                VetoActionBroadcast {
                    session: VetoSessionResponse::from(result.session.clone()),
                    action: VetoActionResponse::from(result.action.clone()),
                    is_complete: false,
                },
            )));
        }
    }
    if result.veto_complete {
        let _ = state.server_assignment_tx.send(session.match_id);
    }
}
