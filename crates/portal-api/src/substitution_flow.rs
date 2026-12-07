//! Match substitutions (§6.8, docs/match-substitutions-investigation.md).
//!
//! A substitution changes who MatchZy lets onto the server for one match.
//! The default is an **addition**: any registered player with a linked Steam
//! ID joins a side for this match and nobody leaves. A swap also removes a
//! player (at a round end, so nobody is kicked mid-round); short-handed
//! removes one and lowers the ready count. Subs are per match: the
//! team-season roster is never touched.
//!
//! Every config the portal builds lists the effective players (roster plus
//! applied/applying additions, minus removals), so a Reload or re-queue keeps
//! the subs. Raw `matchzy_addplayer`/`matchzy_removeplayer` lines run through
//! the admin console are recorded here too ([`record_console_roster_command`]).

use std::collections::{HashMap, HashSet};

use chrono::Utc;
use portal_core::errors::DomainError;
use portal_core::ids::{
    MatchSubstitutionId, PlayerId, TournamentMatchId, TournamentRegistrationId, UserId,
};
use portal_core::types::{
    ReservationStatus, SubstitutionKind, SubstitutionSource, SubstitutionStatus,
    TournamentMatchStatus, substitutes_are_minority,
};
use portal_domain::entities::{MatchSubstitution, ServerReservation, TournamentMatch};
use portal_domain::repositories::{
    AdminServerCommandRepository as _, CreateMatchSubstitution, LeagueTeamMemberRepository as _,
    MatchSubstitutionRepository as _, ScheduleSubstitutionReapply,
    ServerReservationRepository as _, TournamentMatchGameRepository as _,
};
use portal_domain::services::NotificationEvent;
use portal_domain::services::tournament::VetoAuthorizationRole;

use crate::game_server_flow::{
    GameServerSettings, build_config, get_match, reservation_event_token, team_size,
};
use crate::state::AppState;
use crate::websocket::agent_manager::AgentCommand;
use crate::websocket::messages::LobbyBroadcast;

/// Failed attempts (agent offline, RCON error, refused) before an
/// `applying` substitution is marked `failed`. Halftime refusals do not
/// count: they clear on their own.
pub const MAX_APPLY_ATTEMPTS: i32 = 6;

/// What prompted an apply attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyTrigger {
    /// The request itself (or its approval).
    Request,
    /// A MatchZy `round_end` webhook: the only moment a removal may run
    /// while a map is live.
    RoundEnd,
    /// The lifecycle sweep.
    Sweep,
}

/// Who is asking.
#[derive(Debug, Clone, Copy)]
pub struct Requester {
    pub user_id: UserId,
    pub player_id: PlayerId,
    /// Tournament admin (global or scoped to this tournament).
    pub is_admin: bool,
}

/// A substitution request.
#[derive(Debug, Clone, Default)]
pub struct SubstitutionRequest {
    /// Inferred from the players when absent.
    pub kind: Option<SubstitutionKind>,
    /// The side. Inferred from `player_out`, or from the requester's own
    /// side for an addition; required for an admin adding a player.
    pub registration_id: Option<TournamentRegistrationId>,
    pub player_out: Option<PlayerId>,
    pub player_in: Option<PlayerId>,
    /// Admin note, stored on the row.
    pub reason: Option<String>,
    /// Admin only: skip the opposing-roster and eligibility blocks.
    pub override_rules: bool,
}

/// The created row plus the rule warnings shown to the requester.
#[derive(Debug, Clone)]
pub struct SubstitutionOutcome {
    pub substitution: MatchSubstitution,
    pub warnings: Vec<String>,
}

/// Whether a role may change its side's lineup.
///
/// The captain chain (captain, owner, active veto delegate) or a tournament
/// admin. Any member of a PUG side, or a solo player, gets `Player` from the
/// veto check and may not.
#[must_use]
pub const fn manages_lineup(role: VetoAuthorizationRole) -> bool {
    matches!(
        role,
        VetoAuthorizationRole::Captain
            | VetoAuthorizationRole::Owner
            | VetoAuthorizationRole::Delegate
            | VetoAuthorizationRole::TournamentAdmin
    )
}

/// A per-match advisory lock serialising substitution decisions.
///
/// Check + insert + apply run under it, across requests and API instances.
/// The work itself runs on other pool connections; this one only holds the
/// lock. Dropping it (an error, a cancelled request) rolls the transaction
/// back when the connection returns to the pool, which releases the lock.
struct MatchLock(sqlx::Transaction<'static, sqlx::Postgres>);

impl MatchLock {
    async fn acquire(state: &AppState, match_id: TournamentMatchId) -> Result<Self, DomainError> {
        let internal = |e: sqlx::Error| DomainError::Internal(e.to_string());
        let mut tx = state.db_pool.begin().await.map_err(internal)?;
        // A stuck holder must not wedge every later request.
        sqlx::query("SET LOCAL lock_timeout = '15s'")
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("match_substitutions:{match_id}"))
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                DomainError::Conflict(format!(
                    "another substitution for this match is being processed; try again ({e})"
                ))
            })?;
        Ok(Self(tx))
    }

    async fn release(self) {
        if let Err(e) = self.0.rollback().await {
            tracing::warn!(error = %e, "could not release the substitution lock cleanly");
        }
    }
}

/// Request a substitution. Errors are user-facing
/// (`InvalidState`/`NotAuthorized`/`Conflict`).
#[allow(clippy::too_many_lines)]
pub async fn request_substitution(
    state: &AppState,
    match_id: TournamentMatchId,
    requester: Requester,
    request: SubstitutionRequest,
) -> Result<SubstitutionOutcome, DomainError> {
    // One substitution decision at a time per match: the checks below read
    // both sides' lists, and two captains (or a captain and a console add)
    // must not both pass them for the same player.
    //
    // The lock covers the checks and the insert only; the roster edit goes
    // to the server after it is released, so a slow agent does not hold up
    // every other decision for the match. The status guards on each row
    // keep a concurrent cancel or sweep consistent.
    let lock = MatchLock::acquire(state, match_id).await?;
    let result = request_substitution_locked(state, match_id, requester, request).await;
    lock.release().await;
    let SubstitutionOutcome {
        substitution,
        warnings,
    } = result?;
    if substitution.status == SubstitutionStatus::Pending {
        dispatch(state, &substitution).await?;
    }
    broadcast_lineup_update(state, match_id);
    let substitution = reload(state, substitution.id).await?;
    Ok(SubstitutionOutcome {
        substitution,
        warnings,
    })
}

#[allow(clippy::too_many_lines)]
async fn request_substitution_locked(
    state: &AppState,
    match_id: TournamentMatchId,
    requester: Requester,
    request: SubstitutionRequest,
) -> Result<SubstitutionOutcome, DomainError> {
    let match_ = get_match(state, match_id).await?;
    if match_.status.is_terminal() {
        return Err(DomainError::InvalidState(format!(
            "the match is {}; substitutions are closed",
            match_.status
        )));
    }
    let (Some(reg1), Some(reg2)) = (
        match_.participant1_registration_id,
        match_.participant2_registration_id,
    ) else {
        return Err(DomainError::InvalidState(
            "both sides of the match must be decided first".into(),
        ));
    };

    let kind = resolve_kind(&request)?;

    // Which side?
    let mut registration_id = request.registration_id;
    if let Some(reg) = registration_id
        && reg != reg1
        && reg != reg2
    {
        return Err(DomainError::InvalidState(
            "that registration is not playing this match".into(),
        ));
    }
    if let Some(out) = request.player_out {
        let mut out_side = None;
        for reg in [reg1, reg2] {
            if effective_player_ids(state, match_id, reg)
                .await?
                .contains(&out)
            {
                out_side = Some(reg);
                break;
            }
        }
        let Some(out_side) = out_side else {
            return Err(DomainError::InvalidState(
                "the outgoing player is not in this match's effective roster".into(),
            ));
        };
        if registration_id.is_some_and(|r| r != out_side) {
            return Err(DomainError::InvalidState(
                "the outgoing player plays for the other side".into(),
            ));
        }
        registration_id = Some(out_side);
    }
    let registration_id = match registration_id {
        Some(reg) => reg,
        None => own_side(state, requester, reg1, reg2).await?,
    };
    let opponent_id = if registration_id == reg1 { reg2 } else { reg1 };
    let is_team1 = registration_id == reg1;

    // Authority: captain / owner / active delegate (the veto chain), or a
    // tournament admin. A PUG member or solo player (`Player`) is not.
    let role = state
        .veto_authorization_service
        .can_act_for_registration(registration_id, requester.user_id, requester.player_id)
        .await;
    let source = match role {
        Ok(VetoAuthorizationRole::TournamentAdmin) => SubstitutionSource::Admin,
        _ if requester.is_admin => SubstitutionSource::Admin,
        Ok(role) if manages_lineup(role) => SubstitutionSource::Captain,
        _ => {
            return Err(DomainError::NotAuthorized(
                "only the captain (or a veto delegate) can add substitutes".into(),
            ));
        }
    };
    let is_admin = source == SubstitutionSource::Admin;
    if request.override_rules && !is_admin {
        return Err(DomainError::NotAuthorized(
            "only an admin can override the substitution rules".into(),
        ));
    }
    // Once the result is in (or disputed) the lineup is evidence: captains
    // are done; an admin may still correct it, with a reason on the record.
    if matches!(
        match_.status,
        TournamentMatchStatus::AwaitingResult | TournamentMatchStatus::Disputed
    ) {
        if !is_admin {
            return Err(DomainError::InvalidState(format!(
                "the match is {}; ask an organiser to change the lineup",
                match_.status
            )));
        }
        if request
            .reason
            .as_deref()
            .is_none_or(|r| r.trim().is_empty())
        {
            return Err(DomainError::InvalidState(format!(
                "the match is {}; give a reason for changing the lineup now",
                match_.status
            )));
        }
    }

    let reg = state
        .registration_service
        .get_registration(registration_id)
        .await?;
    if reg.team_season_id.is_none() && reg.adhoc_team_id.is_none() && kind.adds() {
        return Err(DomainError::InvalidState(
            "individual registrations cannot add substitutes".into(),
        ));
    }

    let tournament = state
        .tournament_service
        .get_tournament(match_.tournament_id)
        .await?;
    let settings = GameServerSettings::from_tournament_settings(&tournament.settings);
    let reservation = state
        .server_reservation_repo
        .find_live_by_match(match_id)
        .await?;

    let mut warnings = Vec::new();
    if let Some(player_in) = request.player_in {
        let check = check_incoming(
            state,
            &match_,
            &tournament,
            registration_id,
            opponent_id,
            reservation.as_ref(),
            player_in,
        )
        .await?;
        if let Some(conflict) = check.conflict {
            return Err(DomainError::Conflict(conflict));
        }
        if !check.blocks.is_empty() && !request.override_rules {
            let shown = if is_admin {
                &check.blocks
            } else {
                &check.public_blocks
            };
            return Err(DomainError::InvalidState(shown.join("; ")));
        }
        if request.override_rules {
            // Everyone in the match reads the warnings, so they carry the
            // public wording; the exact figures go to the audit log only.
            if !check.blocks.is_empty() {
                tracing::info!(%match_id, admin = %requester.user_id, player_in = %player_in,
                    blocks = ?check.blocks, "substitution rules overridden by an admin");
            }
            warnings.extend(
                check
                    .public_blocks
                    .iter()
                    .map(|b| format!("overridden by an organiser: {b}")),
            );
        }
        let game = state
            .game_repo
            .find_by_id(tournament.game_id.as_uuid())
            .await
            .ok()
            .flatten();
        let (players_per_team, _) = team_size(&settings, game.as_ref());
        if let Some(w) = majority_warning(
            state,
            match_id,
            registration_id,
            player_in,
            request.player_out,
            players_per_team,
        )
        .await?
        {
            warnings.push(w);
        }
    }
    if let Some(out) = request.player_out
        && request.player_in == Some(out)
    {
        return Err(DomainError::InvalidState(
            "the incoming and outgoing player are the same".into(),
        ));
    }

    // Substitutions take effect from the next game (completed games count).
    let completed = state
        .tournament_match_game_repo
        .count_completed(match_id)
        .await
        .unwrap_or(0);
    let from_game_number = i32::try_from(completed).unwrap_or(0) + 1;

    // Policy gate: captains apply straight away unless the tournament wants
    // admin approval; admins never wait for themselves.
    let initial_status = if !is_admin && settings.substitution_policy_admin_approval() {
        SubstitutionStatus::AwaitingApproval
    } else {
        SubstitutionStatus::Pending
    };

    let substitution = state
        .match_substitution_repo
        .create(CreateMatchSubstitution {
            id: MatchSubstitutionId::new(),
            match_id,
            registration_id,
            reservation_id: reservation.as_ref().map(|r| r.id),
            kind,
            source,
            player_out_id: request.player_out,
            player_in_id: request.player_in,
            from_game_number,
            status: initial_status,
            requested_by: requester.user_id,
            reason: request
                .reason
                .as_deref()
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(str::to_string),
            warnings: warnings.clone(),
        })
        .await?;

    tracing::info!(
        %match_id, substitution_id = %substitution.id, %registration_id,
        kind = %kind, source = %source, requested_by = %requester.user_id,
        player_in = ?request.player_in, player_out = ?request.player_out,
        status = %initial_status, is_team1,
        "substitution requested"
    );

    Ok(SubstitutionOutcome {
        substitution,
        warnings,
    })
}

fn resolve_kind(request: &SubstitutionRequest) -> Result<SubstitutionKind, DomainError> {
    let inferred = match (request.player_in.is_some(), request.player_out.is_some()) {
        (true, false) => SubstitutionKind::Add,
        (true, true) => SubstitutionKind::Swap,
        (false, true) => SubstitutionKind::Short,
        (false, false) => {
            return Err(DomainError::InvalidState(
                "name a player to add or to take out".into(),
            ));
        }
    };
    let kind = request.kind.unwrap_or(inferred);
    let valid = match kind {
        SubstitutionKind::Add => inferred == SubstitutionKind::Add,
        SubstitutionKind::Swap => inferred == SubstitutionKind::Swap,
        SubstitutionKind::Short | SubstitutionKind::Remove => inferred == SubstitutionKind::Short,
    };
    if !valid {
        return Err(DomainError::InvalidState(format!(
            "a {kind} needs {}",
            match kind {
                SubstitutionKind::Add => "an incoming player and no outgoing one",
                SubstitutionKind::Swap => "both an incoming and an outgoing player",
                SubstitutionKind::Short | SubstitutionKind::Remove => {
                    "an outgoing player and no incoming one"
                }
            }
        )));
    }
    Ok(kind)
}

/// The side the requester speaks for, when they did not say.
async fn own_side(
    state: &AppState,
    requester: Requester,
    reg1: TournamentRegistrationId,
    reg2: TournamentRegistrationId,
) -> Result<TournamentRegistrationId, DomainError> {
    let mut sides = Vec::new();
    for reg in [reg1, reg2] {
        if let Ok(role) = state
            .veto_authorization_service
            .can_act_for_registration(reg, requester.user_id, requester.player_id)
            .await
            && role != VetoAuthorizationRole::TournamentAdmin
            && manages_lineup(role)
        {
            sides.push(reg);
        }
    }
    match sides.as_slice() {
        [one] => Ok(*one),
        [] if requester.is_admin => Err(DomainError::InvalidState(
            "say which side the player is added to (registration_id)".into(),
        )),
        [] => Err(DomainError::NotAuthorized(
            "only the captain (or a veto delegate) can add substitutes".into(),
        )),
        _ => Err(DomainError::InvalidState(
            "say which side the player is added to (registration_id)".into(),
        )),
    }
}

/// Request-time checks on an incoming player.
#[derive(Debug, Default)]
pub struct IncomingCheck {
    /// Already listed for this match: nothing to do (409).
    pub conflict: Option<String>,
    /// Rule breaches that block a captain (admins may override), in full
    /// (admin-facing: may name ratings).
    pub blocks: Vec<String>,
    /// The same breaches worded for captains: no exact ratings.
    pub public_blocks: Vec<String>,
    pub has_steam: bool,
    pub display_name: String,
}

/// What the incoming-player checks read about a match, loaded once per
/// request (the candidate search checks many players against it).
pub struct IncomingContext {
    tournament_id: portal_core::ids::TournamentId,
    league_id: Option<portal_core::ids::LeagueId>,
    game_id: portal_core::ids::GameId,
    restrictions: portal_domain::entities::eligibility::EligibilityRestrictions,
    own: Vec<PlayerId>,
    opposing: Vec<PlayerId>,
    /// `(ours, theirs)` Steam IDs in the config the server has loaded.
    loaded: Option<(HashSet<String>, HashSet<String>)>,
    /// Applied/applying substitutions, oldest first.
    subs: Vec<MatchSubstitution>,
    opponent_team_season: Option<portal_core::ids::LeagueTeamSeasonId>,
    opponent_name: String,
}

impl IncomingContext {
    pub async fn load(
        state: &AppState,
        match_: &TournamentMatch,
        tournament: &portal_domain::entities::Tournament,
        registration_id: TournamentRegistrationId,
        opponent_id: TournamentRegistrationId,
        reservation: Option<&ServerReservation>,
    ) -> Result<Self, DomainError> {
        let subs = state
            .match_substitution_repo
            .list_effective_by_match(match_.id)
            .await?;
        let mut own = roster_player_ids(state, registration_id).await?;
        fold_substitutions(&mut own, registration_id, &subs);
        let mut opposing = roster_player_ids(state, opponent_id).await?;
        fold_substitutions(&mut opposing, opponent_id, &subs);
        let opponent_reg = state
            .registration_service
            .get_registration(opponent_id)
            .await?;
        Ok(Self {
            tournament_id: tournament.id,
            league_id: tournament.league_id,
            game_id: tournament.game_id,
            restrictions:
                portal_domain::entities::eligibility::EligibilityRestrictions::from_settings(
                    &tournament.settings,
                ),
            own,
            opposing,
            loaded: reservation.and_then(|r| loaded_team_steam_ids(r, registration_id, match_)),
            subs,
            opponent_team_season: opponent_reg.team_season_id,
            opponent_name: opponent_reg.participant_name,
        })
    }

    /// Whether `player_id` came in as a substitute (newest row decides).
    fn is_substitute_in(&self, player_id: PlayerId) -> bool {
        newest_says_in(&self.subs, player_id)
    }
}

/// Check a player who would come in for `registration_id`.
///
/// - must have a linked Steam ID (always blocks);
/// - must not be banned or suspended (always blocks);
/// - must not already be listed for either side (on the loaded server or in
///   the effective lists);
/// - must not be on the opposing roster or effective list (block);
/// - must pass the tournament's per-player eligibility restrictions — the
///   elo caps (block).
#[allow(clippy::too_many_arguments)]
pub async fn check_incoming(
    state: &AppState,
    match_: &TournamentMatch,
    tournament: &portal_domain::entities::Tournament,
    registration_id: TournamentRegistrationId,
    opponent_id: TournamentRegistrationId,
    reservation: Option<&ServerReservation>,
    player_in: PlayerId,
) -> Result<IncomingCheck, DomainError> {
    let ctx = IncomingContext::load(
        state,
        match_,
        tournament,
        registration_id,
        opponent_id,
        reservation,
    )
    .await?;
    let player = state.player_service.get_player(player_in).await?;
    check_incoming_with(state, &ctx, &player).await
}

/// [`check_incoming`] against a context loaded once.
pub async fn check_incoming_with(
    state: &AppState,
    ctx: &IncomingContext,
    player: &portal_domain::entities::Player,
) -> Result<IncomingCheck, DomainError> {
    let player_in = player.id;
    let steam64 = player
        .steam_id
        .as_deref()
        .and_then(|sid| sid.trim().parse::<u64>().ok())
        .map(|s| s.to_string());
    let mut check = IncomingCheck {
        has_steam: steam64.is_some(),
        display_name: player.display_name.clone(),
        ..IncomingCheck::default()
    };
    // A player without a Steam link can never get past MatchZy: that is
    // not overridable.
    let Some(steam64) = steam64 else {
        return Err(DomainError::InvalidState(format!(
            "{} has no linked Steam ID, so the server cannot let them in",
            player.display_name
        )));
    };
    // Banned or suspended players cannot be brought in by anyone.
    if is_barred(state, ctx, player).await? {
        return Err(DomainError::InvalidState(format!(
            "{} is banned or suspended and cannot play",
            player.display_name
        )));
    }

    if ctx.opposing.contains(&player_in)
        || ctx
            .loaded
            .as_ref()
            .is_some_and(|(_, theirs)| theirs.contains(&steam64))
    {
        // A player cannot be listed on both sides of one server config,
        // whoever asks.
        check.conflict = Some(format!(
            "{} is playing for the other side in this match",
            player.display_name
        ));
        return Ok(check);
    }
    // Already listed for this side. When a server has the match loaded,
    // what counts is that config: a player added to the roster after it
    // was built is in the effective list but not on the server, and adding
    // them is exactly what fixes that.
    // A substitution already sent them to the server, whatever the stored
    // config says.
    let already = ctx.own.contains(&player_in)
        && match &ctx.loaded {
            Some((ours, _)) => ours.contains(&steam64) || ctx.is_substitute_in(player_in),
            None => true,
        };
    if already {
        check.conflict = Some(format!("{} is already in the match", player.display_name));
        return Ok(check);
    }

    // Opposing roster (lineup design Q7 / P-26): a player may sub for any
    // team except against their own.
    if let Some(ts) = ctx.opponent_team_season
        && state
            .league_team_member_repo
            .is_member(ts, player_in)
            .await?
    {
        let msg = format!(
            "{} is on {}'s roster and cannot play against them",
            player.display_name, ctx.opponent_name
        );
        check.blocks.push(msg.clone());
        check.public_blocks.push(msg);
    }

    // Elo caps (§5a): the per-player restrictions. Team aggregates are
    // judged on who actually played, at demo review.
    let violations = state
        .eligibility_service
        .check_players(&ctx.restrictions, ctx.game_id, &[player_in])
        .await?;
    for v in violations {
        check
            .blocks
            .push(format!("{}: {}", player.display_name, v.message));
        check.public_blocks.push(format!(
            "{} is {}",
            player.display_name,
            public_restriction(&v.restriction)
        ));
    }
    Ok(check)
}

/// A restriction breach worded without the player's numbers (captains see
/// this; the exact rating is the player's business and the organisers').
fn public_restriction(restriction: &str) -> &'static str {
    match restriction {
        "max_rating_per_player" | "max_peak_rating_per_player" | "max_avg_rating_per_player" => {
            "over the tournament rating cap"
        }
        "min_rating_per_player" => "under the tournament's minimum rating",
        "min_matches_played" => "short of the tournament's minimum matches played",
        "allowed_rank_tiers" => "outside the tournament's allowed rank tiers",
        _ => "not eligible for this tournament",
    }
}

/// Banned (platform, this league or this tournament) or suspended.
async fn is_barred(
    state: &AppState,
    ctx: &IncomingContext,
    player: &portal_domain::entities::Player,
) -> Result<bool, DomainError> {
    if state
        .user_service
        .get_user(player.user_id)
        .await
        .is_ok_and(|u| u.is_restricted())
    {
        return Ok(true);
    }
    let bans = state.ban_service.get_active_bans(player.user_id).await?;
    Ok(bans.iter().filter(|b| b.is_active()).any(|b| {
        use portal_domain::entities::BanType;
        match b.ban_type {
            BanType::Platform => true,
            BanType::Tournament => b.scope_id == Some(ctx.tournament_id.as_uuid()),
            BanType::League => {
                ctx.league_id.is_some() && b.scope_id == ctx.league_id.map(|l| l.as_uuid())
            }
            BanType::Matchmaking | BanType::Chat => false,
        }
    }))
}

/// `(this side's, the other side's)` Steam IDs in the config a server has
/// loaded (`ready`/`live` reservations only).
fn loaded_team_steam_ids(
    reservation: &ServerReservation,
    registration_id: TournamentRegistrationId,
    match_: &TournamentMatch,
) -> Option<(HashSet<String>, HashSet<String>)> {
    if !matches!(
        reservation.status,
        ReservationStatus::Ready | ReservationStatus::Live
    ) {
        return None;
    }
    let config = reservation.match_config.as_ref()?;
    let ids = |team: &str| -> HashSet<String> {
        config
            .get(team)
            .and_then(|t| t.get("players"))
            .and_then(|p| p.as_object())
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default()
    };
    let (team1, team2) = (ids("team1"), ids("team2"));
    if match_.participant1_registration_id == Some(registration_id) {
        Some((team1, team2))
    } else {
        Some((team2, team1))
    }
}

/// The majority rule (lineup design §0.4), advisory at request time:
/// substitutes must be a strict minority of a full lineup.
async fn majority_warning(
    state: &AppState,
    match_id: TournamentMatchId,
    registration_id: TournamentRegistrationId,
    player_in: PlayerId,
    player_out: Option<PlayerId>,
    players_per_team: u32,
) -> Result<Option<String>, DomainError> {
    let roster: HashSet<PlayerId> = roster_player_ids(state, registration_id)
        .await?
        .into_iter()
        .collect();
    let mut listed = effective_player_ids(state, match_id, registration_id).await?;
    if let Some(out) = player_out {
        listed.retain(|p| *p != out);
    }
    listed.push(player_in);
    let subs = listed.iter().filter(|p| !roster.contains(p)).count();
    let lineup = usize::try_from(players_per_team).unwrap_or(5);
    if subs == 0 || substitutes_are_minority(subs, lineup) {
        return Ok(None);
    }
    Ok(Some(format!(
        "{subs} substitutes for a {lineup}-player lineup: the league's majority rule needs \
         rostered players to be the majority, so the match may be flagged at demo review"
    )))
}

/// The registration's roster (team-season or ad-hoc members, or the solo
/// player), without substitutions.
async fn roster_player_ids(
    state: &AppState,
    registration_id: TournamentRegistrationId,
) -> Result<Vec<PlayerId>, DomainError> {
    let reg = state
        .registration_service
        .get_registration(registration_id)
        .await?;
    let mut players = Vec::new();
    if let Some(team_season_id) = reg.team_season_id {
        players.extend(
            state
                .league_team_member_repo
                .list_members_with_players(team_season_id)
                .await?
                .into_iter()
                .map(|m| m.player_id),
        );
    } else if let Some(adhoc_uuid) = reg.adhoc_team_id {
        // Ad-hoc rosters (PUG containers): the members ARE the lineup.
        use portal_domain::repositories::pug::AdhocTeamRepository as _;
        players.extend(
            state
                .adhoc_team_repo
                .list_members(portal_core::AdhocTeamId::from_uuid(adhoc_uuid))
                .await?
                .into_iter()
                .map(|m| m.player_id),
        );
    } else if let Some(player_id) = reg.player_id {
        players.push(player_id);
    }
    Ok(players)
}

/// The players listed for a registration for this match.
///
/// The roster (or solo player) with applied and in-flight substitutions
/// folded in, in request order. This is what every config build, Reload
/// and "who is in the match" check uses.
pub async fn effective_player_ids(
    state: &AppState,
    match_id: TournamentMatchId,
    registration_id: TournamentRegistrationId,
) -> Result<Vec<PlayerId>, DomainError> {
    let mut players = roster_player_ids(state, registration_id).await?;
    let subs = state
        .match_substitution_repo
        .list_effective_by_match(match_id)
        .await?;
    fold_substitutions(&mut players, registration_id, &subs);
    Ok(players)
}

/// Apply substitutions (oldest first) to a roster.
fn fold_substitutions(
    players: &mut Vec<PlayerId>,
    registration_id: TournamentRegistrationId,
    subs: &[MatchSubstitution],
) {
    for sub in subs.iter().filter(|s| s.registration_id == registration_id) {
        if let Some(out) = sub.player_out_id {
            players.retain(|p| *p != out);
        }
        if let Some(player_in) = sub.player_in_id
            && !players.contains(&player_in)
        {
            players.push(player_in);
        }
    }
}

/// Whether `player_id` came into this match as a substitute that is
/// applied or in flight (connect details, lineup and options views).
pub async fn is_substitute_in(
    state: &AppState,
    match_id: TournamentMatchId,
    player_id: PlayerId,
) -> bool {
    let Ok(subs) = state
        .match_substitution_repo
        .list_effective_by_match(match_id)
        .await
    else {
        return false;
    };
    newest_says_in(&subs, player_id)
}

/// The newest row mentioning the player decides whether they came in.
fn newest_says_in(subs: &[MatchSubstitution], player_id: PlayerId) -> bool {
    subs.iter()
        .rev()
        .find(|s| s.player_in_id == Some(player_id) || s.player_out_id == Some(player_id))
        .is_some_and(|s| s.player_in_id == Some(player_id))
}

async fn reload(
    state: &AppState,
    id: MatchSubstitutionId,
) -> Result<MatchSubstitution, DomainError> {
    state
        .match_substitution_repo
        .find_by_id(id)
        .await?
        .ok_or_else(|| DomainError::Internal("substitution vanished".into()))
}

/// Route a `pending` substitution: applied at once before a server has the
/// match (the config built then includes it), parked while a config is
/// loading, sent to the server once it is ready.
async fn dispatch(state: &AppState, substitution: &MatchSubstitution) -> Result<(), DomainError> {
    let reservation = state
        .server_reservation_repo
        .find_live_by_match(substitution.match_id)
        .await?;
    if reservation.as_ref().map(|r| r.id) != substitution.reservation_id {
        state
            .match_substitution_repo
            .set_reservation(substitution.id, reservation.as_ref().map(|r| r.id))
            .await?;
    }
    let substitution = reload(state, substitution.id).await?;
    match reservation {
        None => {
            // Pre-match (or no game server at all): the config built at
            // veto completion reads the effective lists.
            mark_applied(state, &substitution).await?;
        }
        Some(reservation) => match reservation.status {
            ReservationStatus::Pending => {
                // Queued: the stored config predates this sub. Rebuild it.
                mark_applied(state, &substitution).await?;
                rebuild_queued_config(state, &reservation).await;
            }
            ReservationStatus::Configuring => {
                // Being loaded: add on the server once it is ready.
                state
                    .match_substitution_repo
                    .set_status(substitution.id, SubstitutionStatus::Applying, None, None)
                    .await?;
            }
            _ => {
                apply_substitution(state, &substitution, ApplyTrigger::Request).await?;
            }
        },
    }
    Ok(())
}

/// Rebuild a queued reservation's stored config (the event token it was
/// issued is kept).
async fn rebuild_queued_config(state: &AppState, reservation: &ServerReservation) {
    let Some(event_token) = reservation_event_token(reservation) else {
        return;
    };
    let Ok(match_) = get_match(state, reservation.match_id).await else {
        return;
    };
    match build_config(state, &match_, reservation, &event_token).await {
        Ok(config) => {
            if let Err(e) = state
                .server_reservation_repo
                .store_config(reservation.id, &config)
                .await
            {
                tracing::warn!(reservation_id = %reservation.id, error = %e,
                    "could not store the rebuilt config after a substitution");
            }
        }
        Err(reason) => {
            tracing::warn!(reservation_id = %reservation.id, %reason,
                "could not rebuild the queued config after a substitution");
        }
    }
}

async fn mark_applied(
    state: &AppState,
    substitution: &MatchSubstitution,
) -> Result<(), DomainError> {
    if state
        .match_substitution_repo
        .mark_applied(substitution.id, Utc::now())
        .await?
    {
        notify_added(state, substitution).await;
        broadcast_lineup_update(state, substitution.match_id);
    }
    Ok(())
}

async fn notify_added(state: &AppState, substitution: &MatchSubstitution) {
    let Some(player_in) = substitution.player_in_id else {
        return;
    };
    let player_name = player_name(state, player_in).await;
    state
        .notifier
        .emit(NotificationEvent::SubstitutionAdded {
            match_id: substitution.match_id,
            substitution_id: substitution.id.as_uuid(),
            registration_id: substitution.registration_id,
            player_name,
            by_admin: substitution.source != SubstitutionSource::Captain,
        })
        .await;
}

async fn player_name(state: &AppState, player_id: PlayerId) -> String {
    state
        .player_service
        .get_player(player_id)
        .await
        .map_or_else(|_| "a player".to_string(), |p| p.display_name)
}

/// Steam64 of a player, when linked and well-formed.
async fn steam64_of(
    state: &AppState,
    player_id: PlayerId,
) -> Result<Option<(String, String)>, DomainError> {
    let player = state.player_service.get_player(player_id).await?;
    Ok(player
        .steam_id
        .as_deref()
        .and_then(|sid| sid.trim().parse::<u64>().ok())
        .map(|s| (s.to_string(), player.display_name)))
}

/// Send the roster edit for an `applying`/`pending` substitution.
///
/// The add half goes out at once. A removal (swap, short, remove) waits for
/// a `round_end` while a map is live, so nobody is kicked mid-round; in
/// warmup it runs at once. Halftime refusals keep the row `applying`
/// without counting; other failures count towards [`MAX_APPLY_ATTEMPTS`].
#[allow(clippy::too_many_lines)]
async fn apply_substitution(
    state: &AppState,
    substitution: &MatchSubstitution,
    trigger: ApplyTrigger,
) -> Result<(), DomainError> {
    // The caller's copy may be stale: an overlapping retry, a console
    // command or a cancel may have settled the row since it was read.
    // Working from it would send the edit again and record a bogus attempt.
    let fresh = reload(state, substitution.id).await?;
    let substitution = &fresh;
    if !matches!(
        substitution.status,
        SubstitutionStatus::Pending | SubstitutionStatus::Applying
    ) {
        return Ok(());
    }
    let Some(reservation_id) = substitution.reservation_id else {
        return settle_orphan(state, substitution).await;
    };
    let Some(reservation) = state
        .server_reservation_repo
        .find_by_id(reservation_id)
        .await?
    else {
        return settle_orphan(state, substitution).await;
    };
    if !reservation.status.is_live_state() {
        return settle_orphan(state, substitution).await;
    }
    match reservation.status {
        ReservationStatus::Pending => {
            mark_applied(state, substitution).await?;
            rebuild_queued_config(state, &reservation).await;
            return Ok(());
        }
        ReservationStatus::Configuring => {
            if substitution.status != SubstitutionStatus::Applying {
                state
                    .match_substitution_repo
                    .set_status(substitution.id, SubstitutionStatus::Applying, None, None)
                    .await?;
            }
            return Ok(());
        }
        _ => {}
    }
    let Some(server_id) = reservation.server_id else {
        return Err(DomainError::InvalidState(
            "reservation has no server".into(),
        ));
    };
    if substitution.status != SubstitutionStatus::Applying
        && !state
            .match_substitution_repo
            .set_status(substitution.id, SubstitutionStatus::Applying, None, None)
            .await?
    {
        // Settled or withdrawn meanwhile: nothing to send.
        return Ok(());
    }
    let match_ = get_match(state, substitution.match_id).await?;
    let team = if match_.participant1_registration_id == Some(substitution.registration_id) {
        "team1"
    } else {
        "team2"
    };

    // Add half.
    let mut in_on_server = substitution.in_applied_at.is_some();
    if let Some(player_in) = substitution.player_in_id
        && !in_on_server
    {
        let Some((steam64, name)) = steam64_of(state, player_in).await? else {
            return fail(
                state,
                substitution,
                "the incoming player has no linked Steam ID",
            )
            .await;
        };
        let outcome = state
            .agent_manager
            .send_command(
                server_id,
                AgentCommand::RosterEdit {
                    remove: vec![],
                    add: vec![(steam64.clone(), team.to_string(), name)],
                },
            )
            .await;
        let edit = RosterOp::Add {
            already_listed: listed_for_side(state, &reservation, &match_, substitution, &steam64)
                .await,
        };
        if !accepted(state, substitution, outcome, edit, false).await? {
            return Ok(());
        }
        if !state
            .match_substitution_repo
            .mark_in_applied(substitution.id, Utc::now())
            .await?
        {
            undo_withdrawn_add(state, substitution, server_id, steam64).await;
            return Ok(());
        }
        in_on_server = true;
        notify_added(state, substitution).await;
        broadcast_lineup_update(state, substitution.match_id);
    }

    // Remove half.
    if let Some(player_out) = substitution.player_out_id {
        if in_on_server
            && trigger == ApplyTrigger::Sweep
            && substitution.attempts >= MAX_APPLY_ATTEMPTS
        {
            // The removal has kept failing; the side has been told. Only
            // round ends retry it now, so the sweep does not hammer RCON.
            return Ok(());
        }
        if reservation.status == ReservationStatus::Live
            && trigger != ApplyTrigger::RoundEnd
            && !between_rounds(state, server_id).await
        {
            // Wait for the next round end: MatchZy kicks a removed player
            // at once, and nobody should be kicked mid-round.
            tracing::info!(substitution_id = %substitution.id,
                "removal waits for the next round end");
            return Ok(());
        }
        if let Some((steam64, _)) = steam64_of(state, player_out).await? {
            let outcome = state
                .agent_manager
                .send_command(
                    server_id,
                    AgentCommand::RosterEdit {
                        remove: vec![steam64],
                        add: vec![],
                    },
                )
                .await;
            if !accepted(state, substitution, outcome, RosterOp::Remove, in_on_server).await? {
                return Ok(());
            }
        }
        // No Steam ID: they were never on the server's list. Nothing to send.
    }

    if !state
        .match_substitution_repo
        .mark_applied(substitution.id, Utc::now())
        .await?
    {
        tracing::warn!(substitution_id = %substitution.id,
            "substitution changed state while being applied; left as it is");
        return Ok(());
    }
    if substitution.kind == SubstitutionKind::Short {
        update_ready_count(state, &match_, server_id).await;
    }
    broadcast_lineup_update(state, substitution.match_id);
    Ok(())
}

/// Whether the server's last heartbeat says no round is being played
/// (warmup between maps, post-game). Unknown reads as "playing".
async fn between_rounds(state: &AppState, server_id: portal_core::ids::GameServerId) -> bool {
    use portal_core::types::AgentGamestate;
    state
        .game_server_registry
        .get(server_id)
        .await
        .ok()
        .and_then(|server| server.last_gamestate)
        .is_some_and(|g| matches!(g, AgentGamestate::Warmup | AgentGamestate::PostGame))
}

/// The roster edit [`accepted`] is judging.
#[derive(Debug, Clone, Copy)]
enum RosterOp {
    /// `already_listed`: the portal's records put the player on this side
    /// on the server already (the loaded config, or another substitution
    /// that reached the server). MatchZy's "Failed to add" then means the
    /// add is already done.
    Add {
        already_listed: bool,
    },
    Remove,
}

/// Whether the agent's roster edit took effect. RCON "succeeds" whatever
/// MatchZy made of the line, so its reply decides:
///
/// - confirmed (or, for a removal, "not found in any team"; for an add,
///   "Failed to add" when the player is already listed for this side): done;
/// - halftime: wait, without counting an attempt;
/// - anything else, an unrecognised or missing reply included: a failed
///   attempt; after [`MAX_APPLY_ATTEMPTS`] the row fails.
///
/// `add_on_server`: this is a swap's removal half and the incoming player is
/// already playing. Failing the row would drop them from every config (and
/// a Reload would kick them), so the row stays `applying`, the side is told
/// once, and round ends keep retrying the removal.
async fn accepted(
    state: &AppState,
    substitution: &MatchSubstitution,
    outcome: Result<crate::websocket::agent_manager::AgentCommandOutcome, DomainError>,
    op: RosterOp,
    add_on_server: bool,
) -> Result<bool, DomainError> {
    let reason = match outcome {
        Ok(result) if result.ok => {
            let output = result.output.unwrap_or_default();
            match (classify_matchzy_reply(&output), op) {
                (MatchzyReply::Confirmed, _)
                | (MatchzyReply::NotListed, RosterOp::Remove)
                | (
                    MatchzyReply::AddFailed,
                    RosterOp::Add {
                        already_listed: true,
                    },
                ) => return Ok(true),
                (MatchzyReply::Halftime, _) => {
                    tracing::info!(substitution_id = %substitution.id,
                        "roster edit blocked by halftime; will retry");
                    state
                        .match_substitution_repo
                        .set_status(
                            substitution.id,
                            SubstitutionStatus::Applying,
                            Some("waiting for halftime to end"),
                            None,
                        )
                        .await?;
                    return Ok(false);
                }
                (MatchzyReply::Unknown, _) => format!(
                    "MatchZy's reply did not confirm the roster edit ({})",
                    first_line(&output)
                ),
                (MatchzyReply::AddFailed, _) => format!(
                    "MatchZy did not add the player; they may be listed for the other side \
                     or as a spectator ({})",
                    first_line(&output)
                ),
                _ => format!("MatchZy refused the roster edit: {}", first_line(&output)),
            }
        }
        Ok(result) => result
            .error
            .or(result.output)
            .unwrap_or_else(|| "the server refused the roster edit".into()),
        Err(e) => e.to_string(),
    };
    let attempts = state
        .match_substitution_repo
        .record_attempt(substitution.id, &reason)
        .await?;
    tracing::warn!(substitution_id = %substitution.id, attempts, %reason,
        "substitution roster edit failed");
    if attempts >= MAX_APPLY_ATTEMPTS {
        if add_on_server {
            removal_stuck(state, substitution, attempts, &reason).await?;
        } else {
            fail(
                state,
                substitution,
                &format!("gave up after {attempts} attempts: {reason}"),
            )
            .await?;
        }
    }
    Ok(false)
}

/// Whether the portal's records say MatchZy already lists `steam64` for this
/// substitution's side: the loaded config, or another substitution that
/// reached the server for this side and was not undone since.
async fn listed_for_side(
    state: &AppState,
    reservation: &ServerReservation,
    match_: &TournamentMatch,
    substitution: &MatchSubstitution,
    steam64: &str,
) -> bool {
    // Newest first: a substitution that reached the server after the
    // config was loaded (an add, or an applied removal) overrides it.
    if let Some(player_in) = substitution.player_in_id
        && let Ok(subs) = state
            .match_substitution_repo
            .list_effective_by_match(match_.id)
            .await
        && let Some(newest) = subs
            .iter()
            .rev()
            .filter(|s| s.id != substitution.id)
            .find(|s| {
                (s.player_in_id == Some(player_in) && s.in_applied_at.is_some())
                    || (s.player_out_id == Some(player_in)
                        && s.status == SubstitutionStatus::Applied)
            })
    {
        return newest.player_in_id == Some(player_in)
            && newest.in_applied_at.is_some()
            && newest.registration_id == substitution.registration_id;
    }
    loaded_team_steam_ids(reservation, substitution.registration_id, match_)
        .is_some_and(|(ours, theirs)| ours.contains(steam64) && !theirs.contains(steam64))
}

/// A substitution was cancelled or rejected while its add was on the way to
/// the server: take the player off again. If that fails the player may
/// still be listed on the server, so the row says so and it is logged.
async fn undo_withdrawn_add(
    state: &AppState,
    substitution: &MatchSubstitution,
    server_id: portal_core::ids::GameServerId,
    steam64: String,
) {
    tracing::warn!(substitution_id = %substitution.id,
        "substitution withdrawn while being applied; undoing the add");
    let outcome = state
        .agent_manager
        .send_command(
            server_id,
            AgentCommand::RosterEdit {
                remove: vec![steam64.clone()],
                add: vec![],
            },
        )
        .await;
    let problem = match outcome {
        Ok(result) if result.ok => {
            let output = result.output.unwrap_or_default();
            match classify_matchzy_reply(&output) {
                MatchzyReply::Confirmed | MatchzyReply::NotListed => None,
                _ => Some(format!(
                    "MatchZy did not confirm it ({})",
                    first_line(&output)
                )),
            }
        }
        Ok(result) => Some(
            result
                .error
                .or(result.output)
                .unwrap_or_else(|| "the server refused".into()),
        ),
        Err(e) => Some(e.to_string()),
    };
    if let Some(problem) = problem {
        let note = format!(
            "withdrawn while being added, and taking them off the server again failed \
             ({problem}): they may still be listed on the server; run the roster check"
        );
        tracing::error!(match_id = %substitution.match_id, substitution_id = %substitution.id,
            %steam64, %problem, "could not undo the add of a withdrawn substitution");
        if let Err(e) = state
            .match_substitution_repo
            .record_attempt(substitution.id, &note)
            .await
        {
            tracing::warn!(substitution_id = %substitution.id, error = %e,
                "could not note the failed undo");
        }
        broadcast_lineup_update(state, substitution.match_id);
    }
}

/// A swap's removal keeps failing while the incoming player is already on
/// the server. The add stands; the outgoing player is still listed on the
/// server until a round end gets the removal through (or an admin removes
/// them). Tell the side once.
async fn removal_stuck(
    state: &AppState,
    substitution: &MatchSubstitution,
    attempts: i32,
    reason: &str,
) -> Result<(), DomainError> {
    let out_name = match substitution.player_out_id {
        Some(p) => player_name(state, p).await,
        None => "the outgoing player".to_string(),
    };
    let note = format!(
        "{out_name} could not be taken off the server after {attempts} attempts ({reason}); \
         the substitute is playing, and the removal is retried at each round end"
    );
    state
        .match_substitution_repo
        .set_status(
            substitution.id,
            SubstitutionStatus::Applying,
            Some(&note),
            None,
        )
        .await?;
    if attempts > MAX_APPLY_ATTEMPTS {
        // Already reported; the note above keeps the latest error.
        return Ok(());
    }
    tracing::error!(match_id = %substitution.match_id, substitution_id = %substitution.id,
        %reason, "swap removal keeps failing — admin attention needed");
    state
        .notifier
        .emit(NotificationEvent::SubstitutionFailed {
            match_id: substitution.match_id,
            substitution_id: substitution.id.as_uuid(),
            registration_id: substitution.registration_id,
            player_name: out_name,
            reason: note,
        })
        .await;
    broadcast_lineup_update(state, substitution.match_id);
    Ok(())
}

/// Mark a substitution failed and tell its side.
async fn fail(
    state: &AppState,
    substitution: &MatchSubstitution,
    reason: &str,
) -> Result<(), DomainError> {
    state
        .match_substitution_repo
        .set_status(
            substitution.id,
            SubstitutionStatus::Failed,
            Some(reason),
            None,
        )
        .await?;
    tracing::error!(match_id = %substitution.match_id, substitution_id = %substitution.id,
        %reason, "substitution failed — admin attention needed");
    let player = substitution.player_in_id.or(substitution.player_out_id);
    let player_name = match player {
        Some(p) => player_name(state, p).await,
        None => "a player".to_string(),
    };
    state
        .notifier
        .emit(NotificationEvent::SubstitutionFailed {
            match_id: substitution.match_id,
            substitution_id: substitution.id.as_uuid(),
            registration_id: substitution.registration_id,
            player_name,
            reason: reason.to_string(),
        })
        .await;
    broadcast_lineup_update(state, substitution.match_id);
    Ok(())
}

/// An `applying` row whose reservation has ended (Reload, reassignment,
/// series end). A rebuilt config already lists it (the effective lists
/// include `applying` rows), so it is applied unless the match is over.
async fn settle_orphan(
    state: &AppState,
    substitution: &MatchSubstitution,
) -> Result<(), DomainError> {
    let match_ = get_match(state, substitution.match_id).await?;
    if match_.status.is_terminal() {
        if substitution.in_applied_at.is_some() {
            // The player was on the server; only a pending removal is moot.
            state
                .match_substitution_repo
                .mark_applied(substitution.id, Utc::now())
                .await?;
            return Ok(());
        }
        return fail(
            state,
            substitution,
            "the match ended before the substitution reached the server",
        )
        .await;
    }
    if let Some(live) = state
        .server_reservation_repo
        .find_live_by_match(substitution.match_id)
        .await?
        && live.status.is_live_state()
        && live.created_at < substitution.created_at
    {
        // A reservation that predates the row: its config may not list the
        // player. Retry against it.
        state
            .match_substitution_repo
            .set_reservation(substitution.id, Some(live.id))
            .await?;
        let substitution = reload(state, substitution.id).await?;
        return Box::pin(apply_substitution(
            state,
            &substitution,
            ApplyTrigger::Sweep,
        ))
        .await;
    }
    mark_applied(state, substitution).await
}

/// Lower the in-server ready threshold for short-handed sides:
/// `min_players_to_ready` minus the most `short` removals on either side.
async fn update_ready_count(
    state: &AppState,
    match_: &TournamentMatch,
    server_id: portal_core::ids::GameServerId,
) {
    let Ok(tournament) = state
        .tournament_service
        .get_tournament(match_.tournament_id)
        .await
    else {
        return;
    };
    let settings = GameServerSettings::from_tournament_settings(&tournament.settings);
    let game = state
        .game_repo
        .find_by_id(tournament.game_id.as_uuid())
        .await
        .ok()
        .flatten();
    let (_, min_ready) = team_size(&settings, game.as_ref());
    let subs = state
        .match_substitution_repo
        .list_effective_by_match(match_.id)
        .await
        .unwrap_or_default();
    let shorts = [
        match_.participant1_registration_id,
        match_.participant2_registration_id,
    ]
    .into_iter()
    .flatten()
    .map(|reg| {
        subs.iter()
            .filter(|s| s.registration_id == reg && s.kind == SubstitutionKind::Short)
            .count()
    })
    .max()
    .unwrap_or(0);
    let required = ready_required(min_ready, shorts);
    let _ = state
        .agent_manager
        .send_command(
            server_id,
            AgentCommand::Exec {
                command: format!("css_readyrequired {required}"),
            },
        )
        .await;
}

/// `min_ready - shorts`, never below 1.
fn ready_required(min_ready: u32, shorts: usize) -> u32 {
    let shorts = u32::try_from(shorts).unwrap_or(u32::MAX);
    min_ready.saturating_sub(shorts).max(1)
}

/// Retry `applying` substitutions for a reservation (round_end and the
/// lifecycle pass).
pub async fn retry_applying_substitutions(
    state: &AppState,
    reservation: &ServerReservation,
    trigger: ApplyTrigger,
) {
    let Ok(applying) = state
        .match_substitution_repo
        .list_applying_by_reservation(reservation.id)
        .await
    else {
        return;
    };
    for substitution in applying {
        if let Err(e) = apply_substitution(state, &substitution, trigger).await {
            tracing::warn!(substitution_id = %substitution.id, error = %e,
                "substitution retry failed");
        }
    }
}

/// Lifecycle sweep over every `applying` row. Returns the error count.
pub async fn sweep_applying(state: &AppState) -> u32 {
    match state.match_substitution_repo.list_applying(50).await {
        Ok(applying) => {
            let mut errors = 0;
            for substitution in applying {
                if let Err(e) = apply_substitution(state, &substitution, ApplyTrigger::Sweep).await
                {
                    tracing::warn!(substitution_id = %substitution.id, error = %e,
                        "lifecycle: substitution retry failed");
                    errors += 1;
                }
            }
            errors
        }
        Err(e) => {
            tracing::error!(error = %e, "lifecycle: substitution retry sweep failed");
            1
        }
    }
}

fn broadcast_lineup_update(state: &AppState, match_id: TournamentMatchId) {
    if let Some(lobby) = state.veto_lobby_manager.get_lobby(&match_id) {
        lobby.broadcast(LobbyBroadcast::LineupUpdate);
    }
}

/// Apply an admin-approved substitution.
///
/// Re-runs the incoming-player checks under the match lock: the side's
/// request may have been made before another add put the same player on
/// the other side, or before they were banned.
pub async fn approve_and_apply(
    state: &AppState,
    substitution_id: MatchSubstitutionId,
    approved_by: UserId,
) -> Result<(), DomainError> {
    let substitution = state
        .match_substitution_repo
        .find_by_id(substitution_id)
        .await?
        .ok_or_else(|| DomainError::InvalidState("substitution not found".into()))?;
    let lock = MatchLock::acquire(state, substitution.match_id).await?;
    let result = approve_locked(state, substitution_id, approved_by).await;
    lock.release().await;
    // Applied outside the lock, as for a new request.
    let substitution = result?;
    dispatch(state, &substitution).await?;
    broadcast_lineup_update(state, substitution.match_id);
    Ok(())
}

async fn approve_locked(
    state: &AppState,
    substitution_id: MatchSubstitutionId,
    approved_by: UserId,
) -> Result<MatchSubstitution, DomainError> {
    let substitution = reload(state, substitution_id).await?;
    if substitution.status != SubstitutionStatus::AwaitingApproval {
        return Err(DomainError::InvalidState(
            "substitution is not awaiting approval".into(),
        ));
    }
    let match_ = get_match(state, substitution.match_id).await?;
    if match_.status.is_terminal()
        || matches!(
            match_.status,
            TournamentMatchStatus::AwaitingResult | TournamentMatchStatus::Disputed
        )
    {
        return Err(DomainError::InvalidState(format!(
            "the match is {}; reject this and add the player yourself with a reason",
            match_.status
        )));
    }
    if let Some(player_in) = substitution.player_in_id {
        let (Some(reg1), Some(reg2)) = (
            match_.participant1_registration_id,
            match_.participant2_registration_id,
        ) else {
            return Err(DomainError::InvalidState(
                "both sides of the match must be decided first".into(),
            ));
        };
        let opponent_id = if substitution.registration_id == reg1 {
            reg2
        } else {
            reg1
        };
        let tournament = state
            .tournament_service
            .get_tournament(match_.tournament_id)
            .await?;
        let reservation = state
            .server_reservation_repo
            .find_live_by_match(match_.id)
            .await?;
        let check = check_incoming(
            state,
            &match_,
            &tournament,
            substitution.registration_id,
            opponent_id,
            reservation.as_ref(),
            player_in,
        )
        .await?;
        if let Some(conflict) = check.conflict {
            return Err(DomainError::Conflict(conflict));
        }
        if !check.blocks.is_empty() {
            return Err(DomainError::InvalidState(format!(
                "{}; reject this, or add the player yourself with an override",
                check.blocks.join("; ")
            )));
        }
    }
    if !state
        .match_substitution_repo
        .set_status(
            substitution_id,
            SubstitutionStatus::Pending,
            None,
            Some(approved_by),
        )
        .await?
    {
        return Err(DomainError::Conflict(
            "the substitution was withdrawn meanwhile".into(),
        ));
    }
    reload(state, substitution_id).await
}

/// How long after a restore a re-apply is still attempted.
const REAPPLY_WINDOW_MINUTES: i64 = 30;

/// A backup restore was issued: schedule putting the substitutions back.
///
/// MatchZy's `matchzy_loadbackup_url` (`BackupManagement.cs`,
/// `LoadBackupFromURL` → `RestoreRoundBackup`, shobhit-pathak/MatchZy
/// 0.9.1+ @ 14f21f4, which added `backup_loaded`; production runs 0.9.3)
/// replaces `matchzyTeam1`/`matchzyTeam2` with the backup's
/// rosters (the `team1`/`team2` entries, `GetTeamConfig`), and then either
/// changes map (the restore runs again, rosters included, once the new map
/// has loaded), queues the restore until the match goes live (warmup), or
/// loads the round on a timer. Every one of those paths ends in the same
/// timer, which sends `backup_loaded` (`SendBackupRestoredEvents`,
/// `LiveEvents.cs`) after the rosters are final. So the re-apply waits for
/// that event and nothing else: a roster edit sent earlier (when the RCON
/// reply comes back, or at a round end of the round being replaced) can be
/// overwritten, and its replies say nothing about the restored rosters.
///
/// `backup_key` is the stored backup being restored: its rosters are what
/// MatchZy will have, so the re-apply sends exactly the difference.
/// `map_number`/`round_number` are the backup's: MatchZy's `backup_loaded`
/// carries the same two (`MatchZyBackupRestoredEvent`, `Events.cs` /
/// `SendBackupRestoredEvents`, `LiveEvents.cs`: `map_number` is the
/// restored config's current map, `round_number` the backup's `round`). Its
/// `filename` is the GUID name `LoadBackupFromURL` saved the download
/// under, so it cannot be matched. Each schedule is a new generation: a
/// `backup_loaded` for another map/round (a superseded restore) is ignored,
/// and a superseded attempt cannot settle this one. Two restores of the
/// same round cannot be told apart, but they restore the same rosters.
///
/// Returns a note for the admin, `None` when no substitution is affected.
pub async fn schedule_reapply_after_restore(
    state: &AppState,
    reservation: &ServerReservation,
    backup_key: Option<&str>,
    map_number: Option<i32>,
    round_number: Option<i32>,
) -> Option<String> {
    let subs = state
        .match_substitution_repo
        .list_effective_by_match(reservation.match_id)
        .await
        .ok()?;
    if subs.is_empty() {
        return None;
    }
    let note = "Waiting for MatchZy to report the restore loaded; the substitutions the backup \
                predates are then put back. The roster check shows the outcome.";
    if let Err(e) = state
        .server_reservation_repo
        .schedule_substitutions_reapply(
            reservation.id,
            ScheduleSubstitutionReapply {
                generation: uuid::Uuid::now_v7(),
                backup_key,
                map_number,
                round_number,
                note,
            },
        )
        .await
    {
        tracing::error!(reservation_id = %reservation.id, error = %e,
            "could not schedule the substitution re-apply after a restore");
        return Some(format!(
            "The backup's roster replaces the substitutions, and re-applying them could not be \
             scheduled ({e}). Run the roster check and re-add them."
        ));
    }
    Some(
        "The backup's roster replaces the substitutions. They are put back once MatchZy reports \
         the restore loaded; a player the backup lists for the wrong side is removed and re-added \
         (which reconnects them). The roster check shows the outcome."
            .into(),
    )
}

/// What a re-apply after a restore came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReapplyOutcome {
    /// Nothing outstanding (or not loaded yet, or another attempt is in
    /// flight).
    NotDue,
    /// MatchZy confirmed every line (or nothing needed changing).
    Done(String),
    /// Not confirmed; kept for the next round end.
    Retrying(String),
    /// Abandoned: the restore is too old.
    GaveUp(String),
}

/// `backup_loaded` for this reservation: the restore is complete, so the
/// re-apply can run.
pub async fn on_backup_loaded(
    state: &AppState,
    reservation: &ServerReservation,
    server_id: portal_core::ids::GameServerId,
    map_number: Option<i32>,
    round_number: Option<i32>,
) -> ReapplyOutcome {
    match state
        .server_reservation_repo
        .mark_substitutions_reapply_loaded(reservation.id, map_number, round_number)
        .await
    {
        Ok(Some(_)) => reapply_if_due(state, reservation, server_id).await,
        Ok(None) => {
            tracing::info!(reservation_id = %reservation.id, ?map_number, ?round_number,
                "backup_loaded for no outstanding restore (superseded, or none); ignored");
            ReapplyOutcome::NotDue
        }
        Err(e) => {
            tracing::warn!(reservation_id = %reservation.id, error = %e,
                "could not record backup_loaded for the substitution re-apply");
            ReapplyOutcome::NotDue
        }
    }
}

/// Retry an outstanding re-apply (round ends, the lifecycle sweep). Only one whose restore
/// MatchZy has reported loaded is attempted; one that never loads is given
/// up after [`REAPPLY_WINDOW_MINUTES`].
pub async fn reapply_if_due(
    state: &AppState,
    reservation: &ServerReservation,
    server_id: portal_core::ids::GameServerId,
) -> ReapplyOutcome {
    let repo = &state.server_reservation_repo;
    let pending = match repo.substitutions_reapply(reservation.id).await {
        Ok(Some(r)) if r.since.is_some() => r,
        Ok(_) => return ReapplyOutcome::NotDue,
        Err(e) => {
            tracing::warn!(reservation_id = %reservation.id, error = %e,
                "could not read the substitution re-apply state");
            return ReapplyOutcome::NotDue;
        }
    };
    // Once the reservation is over, its server may already host another
    // match: never send it a roster edit. Close the re-apply quietly (no
    // notice — the match it was for has finished).
    if !reservation.status.is_live_state() {
        if let Some(generation) = pending.generation
            && let Err(e) = repo
                .settle_substitutions_reapply(
                    reservation.id,
                    generation,
                    "The reservation ended before the substitutions were put back after \
                     the restore; nothing was sent.",
                    true,
                    false,
                )
                .await
        {
            tracing::warn!(reservation_id = %reservation.id, error = %e,
                "could not close the substitution re-apply of a finished reservation");
        }
        return ReapplyOutcome::NotDue;
    }
    let expired = pending.since.is_some_and(|since| {
        Utc::now() - since > chrono::Duration::minutes(REAPPLY_WINDOW_MINUTES)
    });
    if pending.loaded_at.is_none() {
        if expired && let Some(generation) = pending.generation {
            return give_up(
                state,
                reservation,
                generation,
                "MatchZy never reported the restore loaded".into(),
            )
            .await;
        }
        return ReapplyOutcome::NotDue;
    }
    let claimed = match repo.claim_substitutions_reapply(reservation.id).await {
        Ok(Some(c)) => c,
        Ok(None) => return ReapplyOutcome::NotDue,
        Err(e) => {
            tracing::warn!(reservation_id = %reservation.id, error = %e,
                "could not claim the substitution re-apply");
            return ReapplyOutcome::NotDue;
        }
    };
    let Some(generation) = claimed.generation else {
        return ReapplyOutcome::NotDue;
    };
    let outcome = match reapply_now(state, reservation, server_id, claimed.backup_key.as_deref())
        .await
    {
        Ok(note) => {
            tracing::info!(reservation_id = %reservation.id, match_id = %reservation.match_id,
                %note, "re-applied the substitutions after a backup restore");
            if let Err(e) = repo
                .settle_substitutions_reapply(reservation.id, generation, &note, true, false)
                .await
            {
                tracing::error!(reservation_id = %reservation.id, error = %e,
                    "could not record the substitution re-apply");
            }
            ReapplyOutcome::Done(note)
        }
        Err(problem) if expired => give_up(state, reservation, generation, problem).await,
        Err(problem) => {
            tracing::warn!(reservation_id = %reservation.id, match_id = %reservation.match_id,
                %problem, "substitution re-apply after a restore not confirmed; retried at the next round end");
            let note = format!("Not put back yet ({problem}); retried at the next round end.");
            if let Err(e) = repo
                .settle_substitutions_reapply(reservation.id, generation, &note, false, false)
                .await
            {
                tracing::error!(reservation_id = %reservation.id, error = %e,
                    "could not record the substitution re-apply");
            }
            ReapplyOutcome::Retrying(note)
        }
    };
    broadcast_lineup_update(state, reservation.match_id);
    outcome
}

/// Lifecycle sweep for re-applies past [`REAPPLY_WINDOW_MINUTES`].
///
/// One whose restore never loaded is given up (a match stuck in warmup
/// plays no rounds, so round ends never check); a loaded one is retried
/// once more before giving up.
pub async fn sweep_substitution_reapplies(state: &AppState) -> u32 {
    let cutoff = Utc::now() - chrono::Duration::minutes(REAPPLY_WINDOW_MINUTES);
    let ids = match state
        .server_reservation_repo
        .list_overdue_substitutions_reapply(cutoff)
        .await
    {
        Ok(ids) => ids,
        Err(e) => {
            tracing::warn!(error = %e, "could not list overdue substitution re-applies");
            return 1;
        }
    };
    for id in ids {
        let Ok(Some(reservation)) = state.server_reservation_repo.find_by_id(id).await else {
            continue;
        };
        if let Some(server_id) = reservation.server_id {
            reapply_if_due(state, &reservation, server_id).await;
        } else if let Ok(Some(pending)) = state
            .server_reservation_repo
            .substitutions_reapply(reservation.id)
            .await
            && let Some(generation) = pending.generation
        {
            give_up(
                state,
                &reservation,
                generation,
                "the reservation lost its server".into(),
            )
            .await;
        }
    }
    0
}

/// Abandon a re-apply: record it for the admin views and tell both sides.
async fn give_up(
    state: &AppState,
    reservation: &ServerReservation,
    generation: uuid::Uuid,
    problem: String,
) -> ReapplyOutcome {
    let note = format!(
        "Gave up putting the substitutions back after the restore ({problem}). Run the roster \
         check and re-add them, or Reload."
    );
    tracing::error!(reservation_id = %reservation.id, match_id = %reservation.match_id,
        %problem, "gave up re-applying substitutions after a restore — admin attention needed");
    match state
        .server_reservation_repo
        .settle_substitutions_reapply(reservation.id, generation, &note, true, true)
        .await
    {
        Ok(true) => {}
        // A later restore superseded this one: it has its own re-apply.
        Ok(false) => return ReapplyOutcome::NotDue,
        Err(e) => {
            tracing::error!(reservation_id = %reservation.id, error = %e,
                "could not record the abandoned substitution re-apply");
        }
    }
    // One notice per side that has a substitution on the server.
    if let Ok(subs) = state
        .match_substitution_repo
        .list_effective_by_match(reservation.match_id)
        .await
    {
        let mut told = HashSet::new();
        for sub in subs.iter().rev() {
            if !told.insert(sub.registration_id) {
                continue;
            }
            let player = match sub.player_in_id.or(sub.player_out_id) {
                Some(p) => player_name(state, p).await,
                None => "a substitute".to_string(),
            };
            state
                .notifier
                .emit(NotificationEvent::SubstitutionFailed {
                    match_id: sub.match_id,
                    substitution_id: sub.id.as_uuid(),
                    registration_id: sub.registration_id,
                    player_name: player,
                    reason: format!(
                        "a backup restore put the old lineup back on the server, and the \
                         substitutions could not be re-applied ({problem})"
                    ),
                })
                .await;
        }
    }
    broadcast_lineup_update(state, reservation.match_id);
    ReapplyOutcome::GaveUp(note)
}

/// Steam IDs listed for `team1` and `team2` in a stored MatchZy backup.
///
/// The backup (`CreateMatchZyRoundDataBackup`, `BackupManagement.cs`) is a
/// JSON object of strings; `team1`/`team2` hold the team serialized by
/// Newtonsoft (`GetTeamConfig`), whose `teamPlayers` is the config's
/// `steam64 → name` object (Newtonsoft ignores the `JsonPropertyName`
/// attributes, so the field name is `teamPlayers`; `teamplayers` is also
/// accepted).
#[must_use]
pub fn backup_rosters(backup: &[u8]) -> Option<(HashSet<String>, HashSet<String>)> {
    let root: serde_json::Value = serde_json::from_slice(backup).ok()?;
    let team = |key: &str| -> Option<HashSet<String>> {
        let raw = root.get(key)?;
        let team: serde_json::Value = match raw {
            serde_json::Value::String(s) => serde_json::from_str(s).ok()?,
            other => other.clone(),
        };
        let players = team
            .as_object()?
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("teamplayers"))
            .map(|(_, v)| v)?;
        Some(match players {
            serde_json::Value::Object(o) => o.keys().cloned().collect(),
            serde_json::Value::Array(a) => a
                .iter()
                .filter_map(|v| v.as_str())
                .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
                .map(str::to_string)
                .collect(),
            serde_json::Value::Null => HashSet::new(),
            _ => return None,
        })
    };
    Some((team("team1")?, team("team2")?))
}

/// The roster edit that takes MatchZy from the backup's rosters to the
/// match's lineups as the server had them (substitutions that reached it).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ReapplyDiff {
    /// Steam IDs to remove: listed for the wrong side (re-added below) or
    /// taken out by an applied substitution.
    pub remove: Vec<String>,
    /// `(steam64, team)` to add.
    pub add: Vec<(String, &'static str)>,
    /// Of `remove`, the ones re-added to the other side.
    pub moved: usize,
}

/// Compute [`ReapplyDiff`].
///
/// `wanted` is each side's Steam IDs; `taken_out` the Steam IDs applied
/// substitutions removed; `backup` the restored rosters, `None` when they
/// could not be read (then every substitute is re-added and every
/// taken-out player removed, unverified).
#[must_use]
#[allow(clippy::implicit_hasher)]
pub fn reapply_diff(
    wanted: (&[String], &[String]),
    substitutes: &HashSet<String>,
    taken_out: &[String],
    backup: Option<&(HashSet<String>, HashSet<String>)>,
) -> ReapplyDiff {
    let mut diff = ReapplyDiff::default();
    let all_wanted: HashSet<&String> = wanted.0.iter().chain(wanted.1).collect();
    for (team, ours, other) in [
        ("team1", wanted.0, backup.map(|b| (&b.0, &b.1))),
        ("team2", wanted.1, backup.map(|b| (&b.1, &b.0))),
    ] {
        for steam in ours {
            match other {
                Some((listed_here, listed_there)) => {
                    if listed_here.contains(steam) {
                        continue;
                    }
                    if listed_there.contains(steam) {
                        diff.remove.push(steam.clone());
                        diff.moved += 1;
                    }
                    diff.add.push((steam.clone(), team));
                }
                None => {
                    if substitutes.contains(steam) {
                        diff.add.push((steam.clone(), team));
                    }
                }
            }
        }
    }
    for steam in taken_out {
        if all_wanted.contains(steam) || diff.remove.contains(steam) {
            continue;
        }
        let listed = backup.is_none_or(|(t1, t2)| t1.contains(steam) || t2.contains(steam));
        if listed {
            diff.remove.push(steam.clone());
        }
    }
    diff
}

/// One roster edit sending the [`reapply_diff`].
///
/// The wanted lineups are the server's: the players in the reservation's
/// loaded config, changed by the substitutions that reached the server.
/// A player rostered since the config was built is left out. `Ok(note)` once MatchZy
/// confirmed every line (removals: confirmed or "not found"; adds:
/// confirmed); `Err` with the reason otherwise.
async fn reapply_now(
    state: &AppState,
    reservation: &ServerReservation,
    server_id: portal_core::ids::GameServerId,
    backup_key: Option<&str>,
) -> Result<String, String> {
    let match_ = get_match(state, reservation.match_id)
        .await
        .map_err(|e| e.to_string())?;
    let subs = state
        .match_substitution_repo
        .list_effective_by_match(match_.id)
        .await
        .map_err(|e| e.to_string())?;
    // The server's view: an add counts once it reached the server, a
    // removal once it is applied.
    let on_server: Vec<MatchSubstitution> = subs
        .iter()
        .map(|s| {
            let mut s = s.clone();
            if s.in_applied_at.is_none() {
                s.player_in_id = None;
            }
            if s.status != SubstitutionStatus::Applied {
                s.player_out_id = None;
            }
            s
        })
        .collect();
    let mut wanted: [Vec<String>; 2] = [Vec::new(), Vec::new()];
    let mut names = HashMap::new();
    for (i, reg) in [
        match_.participant1_registration_id,
        match_.participant2_registration_id,
    ]
    .into_iter()
    .enumerate()
    {
        let Some(reg) = reg else { continue };
        let mut players = roster_player_ids(state, reg)
            .await
            .map_err(|e| e.to_string())?;
        fold_substitutions(&mut players, reg, &on_server);
        for player in players {
            if let Ok(Some((steam64, name))) = steam64_of(state, player).await {
                names.insert(steam64.clone(), name);
                wanted[i].push(steam64);
            }
        }
    }
    let mut substitutes = HashSet::new();
    let mut taken_out = Vec::new();
    for sub in &on_server {
        if let Some(p) = sub.player_in_id
            && let Ok(Some((steam64, _))) = steam64_of(state, p).await
        {
            substitutes.insert(steam64);
        }
        if let Some(p) = sub.player_out_id
            && let Ok(Some((steam64, _))) = steam64_of(state, p).await
            && !taken_out.contains(&steam64)
        {
            taken_out.push(steam64);
        }
    }
    // Only players the server was ever given: the loaded config's lists
    // plus the substitutes. Someone rostered after the config was built is
    // not on the server, and a restore must not add them.
    if let Some(config) = reservation.match_config.as_ref() {
        for (i, team) in ["team1", "team2"].into_iter().enumerate() {
            let loaded: HashSet<String> = config
                .get(team)
                .and_then(|t| t.get("players"))
                .and_then(|p| p.as_object())
                .map(|o| o.keys().cloned().collect())
                .unwrap_or_default();
            wanted[i].retain(|steam| loaded.contains(steam) || substitutes.contains(steam));
        }
    }
    let backup = match backup_key {
        Some(key) => match state.demo_upload_storage.read(key).await {
            Ok(bytes) => backup_rosters(&bytes),
            Err(e) => {
                tracing::warn!(reservation_id = %reservation.id, error = %e,
                    "could not read the restored backup; re-applying unverified");
                None
            }
        },
        None => None,
    };
    let diff = reapply_diff(
        (&wanted[0], &wanted[1]),
        &substitutes,
        &taken_out,
        backup.as_ref(),
    );
    if diff.remove.is_empty() && diff.add.is_empty() {
        return Ok(
            "The restored backup already had the current lineups; nothing to put back.".into(),
        );
    }
    let (removes, adds, moved) = (diff.remove.len(), diff.add.len(), diff.moved);
    let add = diff
        .add
        .into_iter()
        .map(|(steam, team)| {
            let name = names
                .get(&steam)
                .cloned()
                .unwrap_or_else(|| "player".into());
            (steam, team.to_string(), name)
        })
        .collect();
    let result = state
        .agent_manager
        .send_command(
            server_id,
            AgentCommand::RosterEdit {
                remove: diff.remove,
                add,
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    if !result.ok {
        return Err(result
            .error
            .or(result.output)
            .unwrap_or_else(|| "the server refused the roster edit".into()));
    }
    let output = result.output.unwrap_or_default();
    // The agent runs the removals, then the adds; MatchZy answers each
    // with one line (engine lines in between are ignored).
    let lines = classify_matchzy_lines(&output);
    let settled = lines.len() == removes + adds
        && lines[..removes]
            .iter()
            .all(|r| matches!(r, MatchzyReply::Confirmed | MatchzyReply::NotListed))
        && lines[removes..]
            .iter()
            .all(|r| *r == MatchzyReply::Confirmed);
    if !settled {
        return Err(format!(
            "MatchZy did not confirm every line ({})",
            first_line(&output)
        ));
    }
    let verified = if backup.is_some() {
        ""
    } else {
        " (the backup's rosters could not be read, so this is unverified)"
    };
    Ok(format!(
        "Put the substitutions back after the restore: {} added, {} removed{}{verified}.",
        adds - moved,
        removes - moved,
        if moved > 0 {
            format!(", {moved} moved to their side (removed and re-added, which reconnects them)")
        } else {
            String::new()
        }
    ))
}

// =============================================================================
// Raw console roster commands (decision D4)
// =============================================================================

/// A parsed `matchzy_addplayer`/`matchzy_removeplayer` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsoleRosterCommand {
    Add { steam64: String, team: String },
    Remove { steam64: String },
}

/// Parse a raw console line. `None` for anything else.
#[must_use]
pub fn parse_console_roster_command(command: &str) -> Option<ConsoleRosterCommand> {
    let mut parts = command.split_whitespace();
    let verb = parts.next()?.to_ascii_lowercase();
    let steam = parts.next()?.trim_matches('"');
    let steam64 = steam.parse::<u64>().ok()?.to_string();
    match verb.as_str() {
        "matchzy_addplayer" => {
            let team = parts.next()?.trim_matches('"').to_ascii_lowercase();
            Some(ConsoleRosterCommand::Add { steam64, team })
        }
        "matchzy_removeplayer" => Some(ConsoleRosterCommand::Remove { steam64 }),
        _ => None,
    }
}

/// What MatchZy's console reply to a roster command says happened.
///
/// The wording is MatchZy's own (`Teams.cs`, `OnAddPlayerCommand` /
/// `OnRemovePlayerCommand`, shobhit-pathak/MatchZy @ 42b71b0):
///
/// - `No match is setup!`
/// - `Cannot add players during halftime. Please wait until the next round starts.`
/// - `Cannot remove players during halftime. Please wait until the next round starts.`
/// - `Usage: matchzy_addplayer <steam64> <team> "<name>"`
/// - `Unknown team: must be one of team1, team2, spec`
/// - `Failed to add player {name} to {team}. They may already be on a team or you provided an invalid Steam ID.`
/// - `Player {name} added to {team} successfully!`
/// - `Invalid Steam64`
/// - `Successfully removed player {steam64}`
/// - `Player {steam64} not found in any team or the Steam ID was invalid.`
///
/// `{name}` is whatever display name was sent, so lines that carry it are
/// matched on their fixed start and end only, and the fixed lines must
/// match whole: a player called "halftime" or "Usage: x" cannot change the
/// verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchzyReply {
    /// `Player … added to … successfully!` / `Successfully removed player …`.
    Confirmed,
    /// `Failed to add player …`: already on a team (any team, spectators
    /// included) or a bad Steam ID. MatchZy does not say which.
    AddFailed,
    /// `Player … not found in any team …`: nothing to remove.
    NotListed,
    /// Refused during halftime; retry later.
    Halftime,
    /// `No match is setup!`
    NoMatch,
    /// Malformed: usage line, unknown team, invalid Steam64, unknown command.
    Refused,
    /// No recognisable reply (RCON may not have carried it back).
    Unknown,
}

impl MatchzyReply {
    /// Which of two verdicts wins when one reply carries several lines
    /// (lower is worse).
    const fn rank(self) -> u8 {
        match self {
            Self::Halftime => 0,
            Self::NoMatch => 1,
            Self::Refused => 2,
            Self::AddFailed => 3,
            Self::NotListed => 4,
            Self::Unknown => 5,
            Self::Confirmed => 6,
        }
    }
}

/// Classify one line of MatchZy's console output.
#[must_use]
pub fn classify_matchzy_line(line: &str) -> MatchzyReply {
    let line = line.trim();
    match line {
        "No match is setup!" => return MatchzyReply::NoMatch,
        "Cannot add players during halftime. Please wait until the next round starts."
        | "Cannot remove players during halftime. Please wait until the next round starts." => {
            return MatchzyReply::Halftime;
        }
        "Unknown team: must be one of team1, team2, spec" | "Invalid Steam64" => {
            return MatchzyReply::Refused;
        }
        _ => {}
    }
    if line.starts_with("Usage: matchzy_")
        || line.starts_with("[CSS] Expected usage:")
        || line.starts_with("Unknown command")
    {
        MatchzyReply::Refused
    } else if line.starts_with("Failed to add player ")
        && line.ends_with(". They may already be on a team or you provided an invalid Steam ID.")
    {
        MatchzyReply::AddFailed
    } else if line.starts_with("Player ")
        && line.ends_with(" not found in any team or the Steam ID was invalid.")
    {
        MatchzyReply::NotListed
    } else if (line.starts_with("Player ") && line.ends_with(" successfully!"))
        || line.starts_with("Successfully removed player ")
    {
        MatchzyReply::Confirmed
    } else {
        MatchzyReply::Unknown
    }
}

/// Every recognised verdict in a reply, in order (unrecognised lines are
/// dropped; an empty list means nothing was recognised).
#[must_use]
pub fn classify_matchzy_lines(output: &str) -> Vec<MatchzyReply> {
    output
        .lines()
        .map(classify_matchzy_line)
        .filter(|r| *r != MatchzyReply::Unknown)
        .collect()
}

/// Classify MatchZy's reply to one `matchzy_addplayer`/`matchzy_removeplayer`:
/// the worst recognised line, or `Unknown` when none is recognised.
#[must_use]
pub fn classify_matchzy_reply(output: &str) -> MatchzyReply {
    classify_matchzy_lines(output)
        .into_iter()
        .min_by_key(|r| r.rank())
        .unwrap_or(MatchzyReply::Unknown)
}

fn first_line(output: &str) -> &str {
    output
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("no reply")
}

/// Record a raw console roster command as an admin substitution.
///
/// Run for a line the server accepted, so a Reload keeps it and the audit
/// shows it. Returns a note for the admin (what was recorded, or why not), or `None`
/// for a line that is not a roster command.
pub async fn record_console_roster_command(
    state: &AppState,
    reservation: Option<&ServerReservation>,
    admin: UserId,
    command: &str,
    output: &str,
) -> Option<String> {
    let parsed = parse_console_roster_command(command)?;
    let Some(reservation) = reservation else {
        return Some(
            "No portal match is loaded on this server, so the roster change was not recorded."
                .into(),
        );
    };
    let reply = classify_matchzy_reply(output);
    match reply {
        MatchzyReply::Halftime => {
            return Some("MatchZy refused it during halftime; nothing was recorded.".into());
        }
        MatchzyReply::NoMatch
        | MatchzyReply::AddFailed
        | MatchzyReply::NotListed
        | MatchzyReply::Refused => {
            return Some(format!(
                "MatchZy did not apply it ({}); nothing was recorded.",
                first_line(output)
            ));
        }
        MatchzyReply::Confirmed | MatchzyReply::Unknown => {}
    }
    let confirmed = reply == MatchzyReply::Confirmed;
    let lock = match MatchLock::acquire(state, reservation.match_id).await {
        Ok(lock) => lock,
        Err(e) => return Some(format!("The roster change was not recorded: {e}")),
    };
    let recorded = record_console(state, reservation, admin, command, parsed, confirmed).await;
    lock.release().await;
    match recorded {
        Ok(note) => Some(note),
        Err(e) => {
            tracing::warn!(reservation_id = %reservation.id, error = %e,
                "could not record a console roster command");
            Some(format!("The roster change was not recorded: {e}"))
        }
    }
}

async fn record_console(
    state: &AppState,
    reservation: &ServerReservation,
    admin: UserId,
    command: &str,
    parsed: ConsoleRosterCommand,
    confirmed: bool,
) -> Result<String, DomainError> {
    let match_ = get_match(state, reservation.match_id).await?;
    let (Some(reg1), Some(reg2)) = (
        match_.participant1_registration_id,
        match_.participant2_registration_id,
    ) else {
        return Ok("The match has no decided sides; nothing was recorded.".into());
    };
    let steam64 = match &parsed {
        ConsoleRosterCommand::Add { steam64, .. } | ConsoleRosterCommand::Remove { steam64 } => {
            steam64.clone()
        }
    };
    let Some(steam_i64) = steam64
        .parse::<u64>()
        .ok()
        .and_then(|id| i64::try_from(id).ok())
    else {
        return Ok("Unreadable Steam ID; nothing was recorded.".into());
    };
    let Some(player) = state.player_service.find_by_steam_id_64(steam_i64).await? else {
        return Ok(format!(
            "No portal player has Steam ID {steam64}: the change was not recorded, and a \
             Reload will drop it. Ask them to link Steam, then add them from the match page."
        ));
    };
    let completed = state
        .tournament_match_game_repo
        .count_completed(match_.id)
        .await
        .unwrap_or(0);
    let from_game_number = i32::try_from(completed).unwrap_or(0) + 1;
    let side_of =
        async |player_id: PlayerId| -> Result<Option<TournamentRegistrationId>, DomainError> {
            for reg in [reg1, reg2] {
                if effective_player_ids(state, match_.id, reg)
                    .await?
                    .contains(&player_id)
                {
                    return Ok(Some(reg));
                }
            }
            Ok(None)
        };
    let current = side_of(player.id).await?;
    let create = |registration_id, kind, out: Option<PlayerId>, player_in: Option<PlayerId>| {
        CreateMatchSubstitution {
            id: MatchSubstitutionId::new(),
            match_id: match_.id,
            registration_id,
            reservation_id: Some(reservation.id),
            kind,
            source: SubstitutionSource::Console,
            player_out_id: out,
            player_in_id: player_in,
            from_game_number,
            // Inserted as applied (the repository stamps the times): it is
            // already on the server, and an applied row is outside the
            // in-flight unique indexes.
            status: SubstitutionStatus::Applied,
            requested_by: admin,
            reason: Some(format!("console: {command}")),
            warnings: vec![],
        }
    };
    let record = async |row: CreateMatchSubstitution| -> Result<(), DomainError> {
        state.match_substitution_repo.create(row).await.map(|_| ())
    };
    // Requests still in flight for this player: the console has just done
    // (or contradicted) what they were waiting to do.
    let in_flight: Vec<MatchSubstitution> = state
        .match_substitution_repo
        .list_by_match(match_.id)
        .await?
        .into_iter()
        .filter(|s| {
            matches!(
                s.status,
                SubstitutionStatus::Pending
                    | SubstitutionStatus::AwaitingApproval
                    | SubstitutionStatus::Applying
            ) && (s.player_in_id == Some(player.id) || s.player_out_id == Some(player.id))
        })
        .collect();
    let superseded = format!("superseded by a console command: {command}");

    let note = match parsed {
        ConsoleRosterCommand::Add { team, .. } => {
            let target = match team.as_str() {
                "team1" => reg1,
                "team2" => reg2,
                _ => {
                    return Ok("Spectator adds are not recorded.".into());
                }
            };
            let mut finished = false;
            for row in &in_flight {
                if row.player_in_id == Some(player.id)
                    && row.registration_id == target
                    && row.in_applied_at.is_none()
                {
                    // The request this add was waiting for: it is done.
                    finished |= finish_add_by_console(state, row, admin).await?;
                } else if row.in_applied_at.is_none() {
                    // Adding them to the other side, or taking them out:
                    // the console says otherwise now.
                    state
                        .match_substitution_repo
                        .set_status(
                            row.id,
                            SubstitutionStatus::Cancelled,
                            Some(&superseded),
                            None,
                        )
                        .await?;
                }
            }
            if finished {
                broadcast_lineup_update(state, match_.id);
                return Ok(format!(
                    "Matched the waiting request to add {}; it is marked as on the server.",
                    player.display_name
                ));
            }
            if current == Some(target) {
                return Ok(format!(
                    "{} is already listed for that side; nothing new was recorded.",
                    player.display_name
                ));
            }
            if let Some(other) = current {
                // A move between sides. MatchZy refuses to add a player who
                // is still on a team, so only its confirmation proves the
                // move happened.
                if !confirmed {
                    return Ok(format!(
                        "MatchZy did not confirm moving {} to the other side, so nothing was \
                         recorded. Run the roster check, then fix it from the match page.",
                        player.display_name
                    ));
                }
                // Record the removal first so no config lists them twice.
                record(create(
                    other,
                    SubstitutionKind::Remove,
                    Some(player.id),
                    None,
                ))
                .await?;
            }
            record(create(target, SubstitutionKind::Add, None, Some(player.id))).await?;
            format!(
                "Recorded {} as an admin substitute; a Reload keeps them.",
                player.display_name
            )
        }
        ConsoleRosterCommand::Remove { .. } => {
            let mut finished = false;
            for row in &in_flight {
                if row.player_out_id == Some(player.id)
                    && (row.player_in_id.is_none() || row.in_applied_at.is_some())
                {
                    // A removal waiting for a round end, a retry or
                    // approval: done (an awaiting one counts as approved by
                    // the admin, so a later approval cannot apply it again
                    // and lower the ready count twice).
                    if row.status == SubstitutionStatus::AwaitingApproval {
                        state
                            .match_substitution_repo
                            .set_status(row.id, SubstitutionStatus::Pending, None, Some(admin))
                            .await?;
                    }
                    let applied = state
                        .match_substitution_repo
                        .mark_applied(row.id, Utc::now())
                        .await?;
                    if applied
                        && row.kind == SubstitutionKind::Short
                        && let Some(server_id) = reservation.server_id
                    {
                        update_ready_count(state, &match_, server_id).await;
                    }
                    finished |= applied;
                } else if row.player_in_id == Some(player.id) && row.in_applied_at.is_none() {
                    state
                        .match_substitution_repo
                        .set_status(
                            row.id,
                            SubstitutionStatus::Cancelled,
                            Some(&superseded),
                            None,
                        )
                        .await?;
                }
            }
            if finished {
                broadcast_lineup_update(state, match_.id);
                return Ok(format!(
                    "Matched the waiting request to take {} out; it is marked as done.",
                    player.display_name
                ));
            }
            let Some(side) = current else {
                return Ok(format!(
                    "{} is not listed for this match; nothing was recorded.",
                    player.display_name
                ));
            };
            record(create(
                side,
                SubstitutionKind::Remove,
                Some(player.id),
                None,
            ))
            .await?;
            format!(
                "Recorded the removal of {}; a Reload keeps them off.",
                player.display_name
            )
        }
    };
    tracing::info!(match_id = %match_.id, %admin, player = %player.display_name,
        %command, "console roster command recorded as a substitution");
    broadcast_lineup_update(state, match_.id);
    Ok(note)
}

/// A console add did what an in-flight add/swap was waiting for. An add is
/// then applied; a swap's add half is marked done and its removal still
/// waits for a round end. An awaiting row counts as approved by the admin.
async fn finish_add_by_console(
    state: &AppState,
    row: &MatchSubstitution,
    admin: UserId,
) -> Result<bool, DomainError> {
    let repo = &state.match_substitution_repo;
    if row.status == SubstitutionStatus::AwaitingApproval {
        repo.set_status(row.id, SubstitutionStatus::Pending, None, Some(admin))
            .await?;
    }
    if row.player_out_id.is_none() {
        return repo.mark_applied(row.id, Utc::now()).await;
    }
    repo.set_status(row.id, SubstitutionStatus::Applying, None, None)
        .await?;
    repo.mark_in_applied(row.id, Utc::now()).await
}

// =============================================================================
// Picker data
// =============================================================================

/// One side's current players and rostered bench, for the substitution
/// picker (§7.2).
pub struct SubstitutionSide {
    pub registration_id: TournamentRegistrationId,
    pub participant_name: String,
    /// `(id, name, has_steam)` of the players listed for the match.
    pub active: Vec<(PlayerId, String, bool)>,
    /// Rostered players not currently listed.
    pub bench: Vec<(PlayerId, String, bool)>,
}

pub async fn substitution_options(
    state: &AppState,
    match_id: TournamentMatchId,
) -> Result<Vec<SubstitutionSide>, DomainError> {
    let match_ = get_match(state, match_id).await?;
    let mut sides = Vec::new();
    for reg_id in [
        match_.participant1_registration_id,
        match_.participant2_registration_id,
    ]
    .into_iter()
    .flatten()
    {
        let reg = state.registration_service.get_registration(reg_id).await?;
        let active_ids = effective_player_ids(state, match_id, reg_id).await?;
        let mut active = Vec::new();
        for player_id in &active_ids {
            if let Ok(player) = state.player_service.get_player(*player_id).await {
                let has_steam = has_steam(player.steam_id.as_deref());
                active.push((*player_id, player.display_name, has_steam));
            }
        }
        let mut bench = Vec::new();
        for player_id in roster_player_ids(state, reg_id).await? {
            if active_ids.contains(&player_id) {
                continue;
            }
            if let Ok(player) = state.player_service.get_player(player_id).await {
                let has_steam = has_steam(player.steam_id.as_deref());
                bench.push((player_id, player.display_name, has_steam));
            }
        }
        sides.push(SubstitutionSide {
            registration_id: reg_id,
            participant_name: reg.participant_name,
            active,
            bench,
        });
    }
    Ok(sides)
}

fn has_steam(steam_id: Option<&str>) -> bool {
    steam_id.is_some_and(|sid| sid.trim().parse::<u64>().is_ok())
}

/// A searchable player for the "add a substitute" picker, with whether the
/// portal would accept them.
pub struct SubstitutionCandidate {
    pub player_id: PlayerId,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub has_steam: bool,
    /// Why the player cannot be added (a captain cannot override).
    pub blocked: Option<String>,
    /// On this side's team-season roster.
    pub rostered: bool,
}

/// Registered players matching `query` (display-name prefix), checked
/// against the request-time rules for `registration_id`.
pub async fn substitution_candidates(
    state: &AppState,
    match_id: TournamentMatchId,
    registration_id: TournamentRegistrationId,
    query: &str,
    limit: i64,
    is_admin: bool,
) -> Result<Vec<SubstitutionCandidate>, DomainError> {
    let match_ = get_match(state, match_id).await?;
    let (Some(reg1), Some(reg2)) = (
        match_.participant1_registration_id,
        match_.participant2_registration_id,
    ) else {
        return Ok(Vec::new());
    };
    if registration_id != reg1 && registration_id != reg2 {
        return Err(DomainError::InvalidState(
            "that registration is not playing this match".into(),
        ));
    }
    let opponent_id = if registration_id == reg1 { reg2 } else { reg1 };
    let tournament = state
        .tournament_service
        .get_tournament(match_.tournament_id)
        .await?;
    let reservation = state
        .server_reservation_repo
        .find_live_by_match(match_id)
        .await?;
    let roster: HashSet<PlayerId> = roster_player_ids(state, registration_id)
        .await?
        .into_iter()
        .collect();
    let filters = portal_domain::repositories::PlayerSearchFilters {
        query: query.trim().to_string(),
        ..Default::default()
    };
    let found = state
        .player_service
        .search_players(&filters, limit, 0)
        .await?;
    // Everything but the player is the same for every row: load it once.
    let ctx = IncomingContext::load(
        state,
        &match_,
        &tournament,
        registration_id,
        opponent_id,
        reservation.as_ref(),
    )
    .await?;
    let mut out = Vec::with_capacity(found.players.len());
    for player in found.players {
        let has_steam = has_steam(player.steam_id.as_deref());
        let blocked = match check_incoming_with(state, &ctx, &player).await {
            Ok(check) => check.conflict.or_else(|| {
                let shown = if is_admin {
                    check.blocks
                } else {
                    check.public_blocks
                };
                (!shown.is_empty()).then(|| shown.join("; "))
            }),
            Err(DomainError::InvalidState(why)) => Some(why),
            Err(e) => return Err(e),
        };
        out.push(SubstitutionCandidate {
            player_id: player.id,
            display_name: player.display_name,
            avatar_url: player.avatar_url,
            has_steam,
            blocked,
            rostered: roster.contains(&player.id),
        });
    }
    Ok(out)
}

/// Raw console roster commands run on this match's reservations, for the
/// Reload warning.
pub async fn console_roster_commands(
    state: &AppState,
    match_id: TournamentMatchId,
) -> Vec<portal_domain::entities::AdminServerCommand> {
    state
        .admin_server_command_repo
        .list_roster_commands_by_match(match_id)
        .await
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_console_roster_commands() {
        assert_eq!(
            parse_console_roster_command(r#"matchzy_addplayer 76561198000000001 team2 "Kongu""#),
            Some(ConsoleRosterCommand::Add {
                steam64: "76561198000000001".into(),
                team: "team2".into()
            })
        );
        assert_eq!(
            parse_console_roster_command("MATCHZY_REMOVEPLAYER 76561198000000002"),
            Some(ConsoleRosterCommand::Remove {
                steam64: "76561198000000002".into()
            })
        );
        assert_eq!(
            parse_console_roster_command("matchzy_addplayer abc team1"),
            None
        );
        assert_eq!(parse_console_roster_command("css_pause"), None);
        assert_eq!(
            parse_console_roster_command("matchzy_addplayer 76561198000000001"),
            None
        );
    }

    #[test]
    fn classifies_matchzy_replies() {
        use MatchzyReply::*;
        for (out, want) in [
            ("Player Kongu added to team2 successfully!", Confirmed),
            ("Successfully removed player 76561198000000001", Confirmed),
            (
                "Player 76561198000000001 not found in any team or the Steam ID was invalid.",
                NotListed,
            ),
            ("Invalid Steam64", Refused),
            (
                "Cannot remove players during halftime. Please wait until the next round starts.",
                Halftime,
            ),
            // An echoed display name cannot change the verdict.
            ("Player halftime added to team1 successfully!", Confirmed),
            (
                "Player Usage: no match added to team2 successfully!",
                Confirmed,
            ),
            (
                "Failed to add player No match is setup! to team1. They may already be on a \
                 team or you provided an invalid Steam ID.",
                AddFailed,
            ),
            // A roster edit's lines: the worst one counts.
            (
                "Successfully removed player 1\nCannot add players during halftime. Please \
                 wait until the next round starts.",
                Halftime,
            ),
            ("No match is setup!", NoMatch),
            (
                "Cannot add players during halftime. Please wait until the next round starts.",
                Halftime,
            ),
            ("Unknown team: must be one of team1, team2, spec", Refused),
            (
                "Usage: matchzy_addplayer <steam64> <team1|team2|spec> \"<name>\"",
                Refused,
            ),
            (
                "Failed to add player Kongu to team1. They may already be on a team or you \
                 provided an invalid Steam ID.",
                AddFailed,
            ),
            ("", Unknown),
            ("ran: matchzy_addplayer 1 team1", Unknown),
        ] {
            assert_eq!(classify_matchzy_reply(out), want, "{out}");
        }
    }

    /// Real replies from production, through the agent (2026-12-07):
    /// engine lines around MatchZy's own line must not change the verdict.
    #[test]
    fn classifies_real_production_replies() {
        use MatchzyReply::*;
        let kick = "Successfully removed player 76561197980210699\n\
             kongpu kicked by Console (NETWORK_DISCONNECT_KICKED)\n\
             Disconnect client 'kongpu' from server: NETWORK_DISCONNECT_KICKED\n\
             Client 12 'kongpu' signon state SIGNONSTATE_FULL -> SIGNONSTATE_NONE";
        for (out, want) in [
            (
                "Player kongpu added to team1 successfully!\n\
                 sv_load_forced_client_names_file: loaded 14 client name(s) to enforce!",
                Confirmed,
            ),
            (
                "Player KinderWayneo added to team1 successfully!\n\
                 sv_load_forced_client_names_file: loaded 15 client name(s) to enforce!",
                Confirmed,
            ),
            (
                "Failed to add player kongpu to team2. They may already be on a team or you \
                 provided an invalid Steam ID.",
                AddFailed,
            ),
            (kick, Confirmed),
            (
                "Player kongpu added to team2 successfully!\n\
                 sv_load_forced_client_names_file: loaded 15 client name(s) to enforce!",
                Confirmed,
            ),
        ] {
            assert_eq!(classify_matchzy_reply(out), want, "{out}");
        }
        // A roster edit (remove, then add): the kick lines sit in between.
        let edit = format!(
            "{kick}\nPlayer kongpu added to team2 successfully!\n\
             sv_load_forced_client_names_file: loaded 15 client name(s) to enforce!"
        );
        assert_eq!(classify_matchzy_reply(&edit), Confirmed);
        assert_eq!(classify_matchzy_lines(&edit), vec![Confirmed, Confirmed]);
    }

    /// The backup format MatchZy writes: string values, the teams
    /// serialized by Newtonsoft (`teamPlayers`).
    #[test]
    fn reads_backup_rosters() {
        let team = |players: &str| {
            format!(
                r#"{{"id":"","teamName":"A","teamFlag":"","teamTag":"","teamPlayers":{players},"seriesScore":0}}"#
            )
        };
        let backup = serde_json::json!({
            "matchid": "7", "round": "03",
            "team1": team(r#"{"1":"a","2":"b"}"#),
            "team2": team(r#"{"3":"c"}"#),
        });
        let (t1, t2) = backup_rosters(backup.to_string().as_bytes()).unwrap();
        assert_eq!(t1, HashSet::from(["1".to_string(), "2".to_string()]));
        assert_eq!(t2, HashSet::from(["3".to_string()]));
        assert!(backup_rosters(b"not json").is_none());
        assert!(backup_rosters(br#"{"team1":"{}"}"#).is_none());
    }

    #[test]
    fn reapply_diff_sends_exactly_the_difference() {
        let set = |ids: &[&str]| ids.iter().map(|s| (*s).to_string()).collect::<HashSet<_>>();
        let v = |ids: &[&str]| ids.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        // Team1 wants 1, 2, sub 9; team2 wants 3 and X=2's teammate moved: 5.
        // 4 was taken out. Backup: team1 {1, 2, 5}, team2 {3, 4}.
        let wanted1 = v(&["1", "2", "9"]);
        let wanted2 = v(&["3", "5"]);
        let backup = (set(&["1", "2", "5"]), set(&["3", "4"]));
        let diff = reapply_diff(
            (&wanted1, &wanted2),
            &set(&["9", "5"]),
            &v(&["4", "5"]),
            Some(&backup),
        );
        // 9 is missing: added. 5 is on the wrong side: removed, re-added.
        // 4 was taken out and the backup lists them: removed. 1, 2, 3 are
        // right already: untouched.
        assert_eq!(diff.remove, v(&["5", "4"]));
        assert_eq!(
            diff.add,
            vec![("9".to_string(), "team1"), ("5".to_string(), "team2")]
        );
        assert_eq!(diff.moved, 1);

        // A backup that already has the substitutes (taken after the adds,
        // or MatchZy has not swapped the rosters yet): nothing to send.
        let current = (set(&["1", "2", "9"]), set(&["3", "5"]));
        let diff = reapply_diff(
            (&wanted1, &wanted2),
            &set(&["9", "5"]),
            &v(&["4"]),
            Some(&current),
        );
        assert_eq!(diff, ReapplyDiff::default());

        // Unreadable backup: every substitute re-added, taken-out removed.
        let diff = reapply_diff((&wanted1, &wanted2), &set(&["9", "5"]), &v(&["4"]), None);
        assert_eq!(
            diff.add,
            vec![("9".to_string(), "team1"), ("5".to_string(), "team2")]
        );
        assert_eq!(diff.remove, v(&["4"]));
        assert_eq!(diff.moved, 0);
    }

    #[test]
    fn ready_count_drops_per_short_and_never_below_one() {
        assert_eq!(ready_required(5, 0), 5);
        assert_eq!(ready_required(5, 1), 4);
        assert_eq!(ready_required(5, 2), 3);
        assert_eq!(ready_required(2, 5), 1);
    }

    #[test]
    fn kinds_are_inferred_and_checked() {
        let add = SubstitutionRequest {
            player_in: Some(PlayerId::new()),
            ..Default::default()
        };
        assert_eq!(resolve_kind(&add).unwrap(), SubstitutionKind::Add);
        let swap = SubstitutionRequest {
            player_in: Some(PlayerId::new()),
            player_out: Some(PlayerId::new()),
            ..Default::default()
        };
        assert_eq!(resolve_kind(&swap).unwrap(), SubstitutionKind::Swap);
        let short = SubstitutionRequest {
            player_out: Some(PlayerId::new()),
            ..Default::default()
        };
        assert_eq!(resolve_kind(&short).unwrap(), SubstitutionKind::Short);
        let remove = SubstitutionRequest {
            kind: Some(SubstitutionKind::Remove),
            ..short.clone()
        };
        assert_eq!(resolve_kind(&remove).unwrap(), SubstitutionKind::Remove);
        let bad = SubstitutionRequest {
            kind: Some(SubstitutionKind::Add),
            ..short
        };
        assert!(resolve_kind(&bad).is_err());
        assert!(resolve_kind(&SubstitutionRequest::default()).is_err());
    }
}
