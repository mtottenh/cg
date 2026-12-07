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

use std::collections::HashSet;

use chrono::Utc;
use portal_core::errors::DomainError;
use portal_core::ids::{
    MatchSubstitutionId, PlayerId, TournamentMatchId, TournamentRegistrationId, UserId,
};
use portal_core::types::{
    ReservationStatus, SubstitutionKind, SubstitutionSource, SubstitutionStatus,
    substitutes_are_minority,
};
use portal_domain::entities::{MatchSubstitution, ServerReservation, TournamentMatch};
use portal_domain::repositories::{
    AdminServerCommandRepository as _, CreateMatchSubstitution, LeagueTeamMemberRepository as _,
    MatchSubstitutionRepository as _, ServerReservationRepository as _,
    TournamentMatchGameRepository as _,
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

/// Request a substitution. Errors are user-facing
/// (`InvalidState`/`NotAuthorized`/`Conflict`).
#[allow(clippy::too_many_lines)]
pub async fn request_substitution(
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
    // tournament admin.
    let role = state
        .veto_authorization_service
        .can_act_for_registration(registration_id, requester.user_id, requester.player_id)
        .await;
    let source = match role {
        Ok(VetoAuthorizationRole::TournamentAdmin) => SubstitutionSource::Admin,
        Ok(_) if requester.is_admin => SubstitutionSource::Admin,
        Ok(_) => SubstitutionSource::Captain,
        Err(_) if requester.is_admin => SubstitutionSource::Admin,
        Err(_) => {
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
            return Err(DomainError::InvalidState(check.blocks.join("; ")));
        }
        if request.override_rules {
            warnings.extend(check.blocks.iter().map(|b| format!("overridden: {b}")));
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

    if initial_status == SubstitutionStatus::Pending {
        dispatch(state, &substitution).await?;
    }
    broadcast_lineup_update(state, match_id);
    let substitution = reload(state, substitution.id).await?;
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
    /// Rule breaches that block a captain (admins may override).
    pub blocks: Vec<String>,
    pub has_steam: bool,
    pub display_name: String,
}

/// Check a player who would come in for `registration_id`.
///
/// - must have a linked Steam ID (always blocks);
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
    let player = state.player_service.get_player(player_in).await?;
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

    let own = effective_player_ids(state, match_.id, registration_id).await?;
    let opposing = effective_player_ids(state, match_.id, opponent_id).await?;
    let loaded = reservation.and_then(|r| loaded_team_steam_ids(r, registration_id, match_));

    if opposing.contains(&player_in)
        || loaded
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
    let already = own.contains(&player_in)
        && match &loaded {
            Some((ours, _)) => {
                ours.contains(&steam64) || is_substitute_in(state, match_.id, player_in).await
            }
            None => true,
        };
    if already {
        check.conflict = Some(format!("{} is already in the match", player.display_name));
        return Ok(check);
    }

    // Opposing roster (lineup design Q7 / P-26): a player may sub for any
    // team except against their own.
    let opponent_reg = state
        .registration_service
        .get_registration(opponent_id)
        .await?;
    if let Some(ts) = opponent_reg.team_season_id
        && state
            .league_team_member_repo
            .is_member(ts, player_in)
            .await?
    {
        check.blocks.push(format!(
            "{} is on {}'s roster and cannot play against them",
            player.display_name, opponent_reg.participant_name
        ));
    }

    // Elo caps (§5a): the per-player restrictions. Team aggregates are
    // judged on who actually played, at demo review.
    let restrictions = portal_domain::entities::eligibility::EligibilityRestrictions::from_settings(
        &tournament.settings,
    );
    let violations = state
        .eligibility_service
        .check_players(&restrictions, tournament.game_id, &[player_in])
        .await?;
    for v in violations {
        check
            .blocks
            .push(format!("{}: {}", player.display_name, v.message));
    }
    Ok(check)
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
    // The newest row mentioning the player decides.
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
    state
        .match_substitution_repo
        .mark_applied(substitution.id, Utc::now())
        .await?;
    notify_added(state, substitution).await;
    broadcast_lineup_update(state, substitution.match_id);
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
    if substitution.status != SubstitutionStatus::Applying {
        state
            .match_substitution_repo
            .set_status(substitution.id, SubstitutionStatus::Applying, None, None)
            .await?;
    }
    let match_ = get_match(state, substitution.match_id).await?;
    let team = if match_.participant1_registration_id == Some(substitution.registration_id) {
        "team1"
    } else {
        "team2"
    };

    // Add half.
    if let Some(player_in) = substitution.player_in_id
        && substitution.in_applied_at.is_none()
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
                    add: vec![(steam64, team.to_string(), name)],
                },
            )
            .await;
        if !accepted(state, substitution, outcome).await? {
            return Ok(());
        }
        state
            .match_substitution_repo
            .mark_in_applied(substitution.id, Utc::now())
            .await?;
        notify_added(state, substitution).await;
        broadcast_lineup_update(state, substitution.match_id);
    }

    // Remove half.
    if let Some(player_out) = substitution.player_out_id {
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
            if !accepted(state, substitution, outcome).await? {
                return Ok(());
            }
        }
        // No Steam ID: they were never on the server's list. Nothing to send.
    }

    state
        .match_substitution_repo
        .mark_applied(substitution.id, Utc::now())
        .await?;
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

/// Whether the agent accepted a roster edit. A refusal is recorded: a
/// halftime refusal just waits, anything else counts as an attempt and the
/// row fails after [`MAX_APPLY_ATTEMPTS`].
async fn accepted(
    state: &AppState,
    substitution: &MatchSubstitution,
    outcome: Result<crate::websocket::agent_manager::AgentCommandOutcome, DomainError>,
) -> Result<bool, DomainError> {
    let reason = match outcome {
        Ok(result) if result.ok => {
            let output = result.output.unwrap_or_default();
            // MatchZy refuses roster commands during halftime (§2.1); the
            // console output is the only signal.
            if output.to_ascii_lowercase().contains("halftime") {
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
            return Ok(true);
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
        fail(
            state,
            substitution,
            &format!("gave up after {attempts} attempts: {reason}"),
        )
        .await?;
    }
    Ok(false)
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
    if substitution.status != SubstitutionStatus::AwaitingApproval {
        return Err(DomainError::InvalidState(
            "substitution is not awaiting approval".into(),
        ));
    }
    let match_ = get_match(state, substitution.match_id).await?;
    if match_.status.is_terminal() {
        return Err(DomainError::InvalidState(format!(
            "the match is {}; substitutions are closed",
            match_.status
        )));
    }
    state
        .match_substitution_repo
        .set_status(
            substitution_id,
            SubstitutionStatus::Pending,
            None,
            Some(approved_by),
        )
        .await?;
    let substitution = reload(state, substitution_id).await?;
    dispatch(state, &substitution).await?;
    broadcast_lineup_update(state, substitution.match_id);
    Ok(())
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
    if output.to_ascii_lowercase().contains("halftime") {
        return Some("MatchZy refused it during halftime; nothing was recorded.".into());
    }
    match record_console(state, reservation, admin, command, parsed).await {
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
            status: SubstitutionStatus::Applied,
            requested_by: admin,
            reason: Some(format!("console: {command}")),
            warnings: vec![],
        }
    };
    let record = async |row: CreateMatchSubstitution| -> Result<(), DomainError> {
        let created = state.match_substitution_repo.create(row).await?;
        state
            .match_substitution_repo
            .mark_applied(created.id, Utc::now())
            .await
    };

    let note = match parsed {
        ConsoleRosterCommand::Add { team, .. } => {
            let target = match team.as_str() {
                "team1" => reg1,
                "team2" => reg2,
                _ => {
                    return Ok("Spectator adds are not recorded.".into());
                }
            };
            if current == Some(target) {
                return Ok(format!(
                    "{} is already listed for that side; nothing new was recorded.",
                    player.display_name
                ));
            }
            if let Some(other) = current {
                // Moved between sides: record the removal first so no
                // config lists them twice.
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
    let mut out = Vec::with_capacity(found.players.len());
    for player in found.players {
        let has_steam = has_steam(player.steam_id.as_deref());
        let blocked = if has_steam {
            match check_incoming(
                state,
                &match_,
                &tournament,
                registration_id,
                opponent_id,
                reservation.as_ref(),
                player.id,
            )
            .await
            {
                Ok(check) => check
                    .conflict
                    .or_else(|| (!check.blocks.is_empty()).then(|| check.blocks.join("; "))),
                Err(e) => Some(e.to_string()),
            }
        } else {
            Some(format!(
                "{} has no linked Steam ID, so the server cannot let them in",
                player.display_name
            ))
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
