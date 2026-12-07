//! Match substitution endpoints (§6.8; docs/match-substitutions-investigation.md).
//!
//! A captain (or veto delegate, or tournament admin) adds a player to their
//! side for one match; the default is an addition, nobody leaves. Swap and
//! short-handed are also available. See `crate::substitution_flow`.

use crate::dto::common::DataResponse;
use crate::error::{ApiError, ApiResult};
use crate::extractors::{AuthenticatedUser, PermissionChecker};
use crate::state::AppState;
use crate::substitution_flow::{self, Requester, SubstitutionRequest};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use portal_core::ids::{
    MatchSubstitutionId, PlayerId, TournamentMatchId, TournamentRegistrationId,
};
use portal_core::permissions;
use portal_core::types::{SubstitutionKind, SubstitutionSource, SubstitutionStatus};
use portal_domain::entities::MatchSubstitution;
use portal_domain::repositories::{MatchSubstitutionRepository, TournamentMatchRepository as _};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use validator::Validate;

fn get_request_id(headers: &HeaderMap) -> &str {
    headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown")
}

/// Request a substitution: add a player (default), swap, or play short.
#[derive(Debug, Deserialize, ToSchema, Validate)]
pub struct CreateSubstitutionRequest {
    /// `add` (default when only `player_in_id` is given), `swap`, `short`,
    /// or `remove` (take a player off without lowering the ready count).
    pub kind: Option<SubstitutionKind>,
    /// The side. Inferred from `player_out_id`, or from the caller's own
    /// side; an admin adding a player must give it.
    pub registration_id: Option<String>,
    /// Player leaving (swap, short, remove).
    pub player_out_id: Option<String>,
    /// Player coming in (add, swap): any registered player with a linked
    /// Steam ID who is not on the opposing side.
    pub player_in_id: Option<String>,
    /// Admin note, kept on the audit row.
    #[validate(length(max = 500))]
    pub reason: Option<String>,
    /// Admin only: skip the opposing-roster and elo-cap blocks.
    #[serde(default)]
    pub override_rules: bool,
}

/// A substitution request and its lifecycle state.
#[derive(Debug, Serialize, ToSchema)]
pub struct SubstitutionResponse {
    pub id: String,
    pub match_id: String,
    pub registration_id: String,
    pub participant_name: Option<String>,
    pub kind: SubstitutionKind,
    pub source: SubstitutionSource,
    pub player_out_id: Option<String>,
    pub player_out_name: Option<String>,
    pub player_in_id: Option<String>,
    pub player_in_name: Option<String>,
    /// First game the substitution applies from (1-indexed).
    pub from_game_number: i32,
    pub status: SubstitutionStatus,
    pub requested_by: String,
    pub requested_by_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approved_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Rule warnings shown when it was requested (majority rule).
    pub warnings: Vec<String>,
    /// Failed attempts to apply it on the server.
    pub attempts: i32,
    /// The incoming player is on the server; a swap's removal may still be
    /// waiting for the next round end.
    pub player_in_on_server: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applied_at: Option<String>,
    pub created_at: String,
}

impl From<MatchSubstitution> for SubstitutionResponse {
    fn from(s: MatchSubstitution) -> Self {
        Self {
            id: s.id.to_string(),
            match_id: s.match_id.to_string(),
            registration_id: s.registration_id.to_string(),
            participant_name: None,
            kind: s.kind,
            source: s.source,
            player_out_id: s.player_out_id.map(|p| p.to_string()),
            player_out_name: None,
            player_in_id: s.player_in_id.map(|p| p.to_string()),
            player_in_name: None,
            from_game_number: s.from_game_number,
            status: s.status,
            requested_by: s.requested_by.to_string(),
            requested_by_name: None,
            approved_by: s.approved_by.map(|u| u.to_string()),
            failure_reason: s.failure_reason,
            reason: s.reason,
            warnings: s.warnings,
            attempts: s.attempts,
            player_in_on_server: s.in_applied_at.is_some(),
            applied_at: s.applied_at.map(|at| at.to_rfc3339()),
            created_at: s.created_at.to_rfc3339(),
        }
    }
}

async fn player_name(state: &AppState, player: Option<PlayerId>) -> Option<String> {
    state
        .player_service
        .get_player(player?)
        .await
        .ok()
        .map(|p| p.display_name)
}

/// Fill in display names (players, requester, side).
async fn describe(state: &AppState, s: MatchSubstitution) -> SubstitutionResponse {
    let player_in_name = player_name(state, s.player_in_id).await;
    let player_out_name = player_name(state, s.player_out_id).await;
    let requested_by_name = state
        .player_service
        .get_players_by_user_ids(&[s.requested_by])
        .await
        .ok()
        .and_then(|p| p.into_iter().next())
        .map(|p| p.display_name);
    let participant_name = state
        .registration_service
        .get_registration(s.registration_id)
        .await
        .ok()
        .map(|r| r.participant_name);
    SubstitutionResponse {
        participant_name,
        player_out_name,
        player_in_name,
        requested_by_name,
        ..SubstitutionResponse::from(s)
    }
}

/// Global tournament admin, or scoped to this match's tournament.
pub(crate) async fn is_match_admin(
    state: &AppState,
    perm_checker: &PermissionChecker,
    auth: &AuthenticatedUser,
    match_id: TournamentMatchId,
) -> bool {
    if perm_checker
        .has_permission(auth, permissions::admin::TOURNAMENTS_MANAGE_ANY)
        .await
    {
        return true;
    }
    let Ok(Some(match_)) = state.tournament_match_repo.find_by_id(match_id).await else {
        return false;
    };
    perm_checker
        .require_tournament_permission(
            auth,
            match_.tournament_id.as_uuid(),
            permissions::tournament::PARTICIPANTS_MANAGE,
        )
        .await
        .is_ok()
}

async fn require_match_participant(
    state: &AppState,
    match_id: TournamentMatchId,
    auth: &AuthenticatedUser,
    perm_checker: &PermissionChecker,
) -> Result<(), ApiError> {
    if is_match_admin(state, perm_checker, auth, match_id).await
        || super::match_server::is_participant(state, match_id, auth).await?
    {
        Ok(())
    } else {
        Err(ApiError::forbidden(
            "only match participants and admins may view this",
        ))
    }
}

fn parse_match_id(raw: &str) -> Result<TournamentMatchId, ApiError> {
    raw.parse()
        .map_err(|_| ApiError::bad_request("invalid match id"))
}

fn parse_opt<T: std::str::FromStr>(raw: Option<&str>, what: &str) -> Result<Option<T>, ApiError> {
    raw.map(str::parse)
        .transpose()
        .map_err(|_| ApiError::bad_request(format!("invalid {what}")))
}

/// The substitution, checked to belong to the match in the path.
async fn load_for_match(
    state: &AppState,
    match_id: &str,
    substitution_id: &str,
) -> Result<MatchSubstitution, ApiError> {
    let match_id = parse_match_id(match_id)?;
    let id: MatchSubstitutionId = substitution_id
        .parse()
        .map_err(|_| ApiError::bad_request("invalid substitution id"))?;
    let substitution = state
        .match_substitution_repo
        .find_by_id(id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("substitution not found"))?;
    if substitution.match_id != match_id {
        return Err(ApiError::not_found("substitution not found"));
    }
    Ok(substitution)
}

/// Add a substitute, swap, or play short (captain / delegate / admin).
///
/// Captains add without approval unless the tournament sets
/// `settings.game_server.substitution_policy = "admin_approval"`. Works
/// before the match (the first server config lists the player) and while
/// it is live (the player is added on the server at once).
#[utoipa::path(
    post,
    path = "/v1/matches/{match_id}/substitutions",
    params(("match_id" = String, Path, description = "Match ID")),
    request_body = CreateSubstitutionRequest,
    responses(
        (status = 201, description = "Substitution created", body = DataResponse<SubstitutionResponse>),
        (status = 400, description = "Not allowed (rules, state)", body = ApiError),
        (status = 403, description = "Not the captain/delegate/admin", body = ApiError),
        (status = 409, description = "Already in the match or in flight", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "match_lifecycle"
)]
pub async fn create_substitution(
    State(state): State<AppState>,
    auth: AuthenticatedUser,
    perm_checker: PermissionChecker,
    headers: HeaderMap,
    Path(match_id): Path<String>,
    Json(body): Json<CreateSubstitutionRequest>,
) -> ApiResult<(StatusCode, Json<DataResponse<SubstitutionResponse>>)> {
    let request_id = get_request_id(&headers);
    body.validate()
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let match_id = parse_match_id(&match_id)?;
    let request = SubstitutionRequest {
        kind: body.kind,
        registration_id: parse_opt::<TournamentRegistrationId>(
            body.registration_id.as_deref(),
            "registration_id",
        )?,
        player_out: parse_opt::<PlayerId>(body.player_out_id.as_deref(), "player_out_id")?,
        player_in: parse_opt::<PlayerId>(body.player_in_id.as_deref(), "player_in_id")?,
        reason: body.reason,
        override_rules: body.override_rules,
    };
    let requester = Requester {
        user_id: auth.user_id,
        player_id: auth.player_id,
        is_admin: is_match_admin(&state, &perm_checker, &auth, match_id).await,
    };
    let outcome = substitution_flow::request_substitution(&state, match_id, requester, request)
        .await
        .map_err(ApiError::from)?;

    Ok((
        StatusCode::CREATED,
        Json(DataResponse::new(
            describe(&state, outcome.substitution).await,
            request_id,
        )),
    ))
}

/// List a match's substitutions (participants and admins).
#[utoipa::path(
    get,
    path = "/v1/matches/{match_id}/substitutions",
    params(("match_id" = String, Path, description = "Match ID")),
    responses(
        (status = 200, description = "Substitutions", body = DataResponse<Vec<SubstitutionResponse>>),
    ),
    security(("bearer_auth" = [])),
    tag = "match_lifecycle"
)]
pub async fn list_substitutions(
    State(state): State<AppState>,
    auth: AuthenticatedUser,
    perm_checker: PermissionChecker,
    headers: HeaderMap,
    Path(match_id): Path<String>,
) -> ApiResult<Json<DataResponse<Vec<SubstitutionResponse>>>> {
    let request_id = get_request_id(&headers);
    let match_id = parse_match_id(&match_id)?;
    require_match_participant(&state, match_id, &auth, &perm_checker).await?;
    let subs = state
        .match_substitution_repo
        .list_by_match(match_id)
        .await
        .map_err(ApiError::from)?;
    let mut out = Vec::with_capacity(subs.len());
    for s in subs {
        out.push(describe(&state, s).await);
    }
    Ok(Json(DataResponse::new(out, request_id)))
}

/// Cancel a substitution before it reaches the server (requester or admin).
#[utoipa::path(
    delete,
    path = "/v1/matches/{match_id}/substitutions/{substitution_id}",
    params(
        ("match_id" = String, Path, description = "Match ID"),
        ("substitution_id" = String, Path, description = "Substitution ID"),
    ),
    responses(
        (status = 204, description = "Cancelled"),
        (status = 400, description = "Already applied", body = ApiError),
        (status = 403, description = "Not the requester", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "match_lifecycle"
)]
pub async fn cancel_substitution(
    State(state): State<AppState>,
    auth: AuthenticatedUser,
    perm_checker: PermissionChecker,
    Path((match_id, substitution_id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let substitution = load_for_match(&state, &match_id, &substitution_id).await?;
    let is_admin = is_match_admin(&state, &perm_checker, &auth, substitution.match_id).await;
    if substitution.requested_by != auth.user_id && !is_admin {
        return Err(ApiError::forbidden("only the requester can cancel"));
    }
    if !matches!(
        substitution.status,
        SubstitutionStatus::Pending
            | SubstitutionStatus::AwaitingApproval
            | SubstitutionStatus::Applying
    ) {
        return Err(ApiError::bad_request(
            "only a substitution that has not been applied can be cancelled",
        ));
    }
    if substitution.in_applied_at.is_some() {
        return Err(ApiError::bad_request(
            "the player is already on the server; take them out with a new request instead",
        ));
    }
    if !state
        .match_substitution_repo
        .set_status(substitution.id, SubstitutionStatus::Cancelled, None, None)
        .await
        .map_err(ApiError::from)?
    {
        return Err(ApiError::conflict(
            "the substitution reached the server (or was settled) meanwhile; reload and check",
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Approve a substitution (admin; `admin_approval` policy).
#[utoipa::path(
    post,
    path = "/v1/matches/{match_id}/substitutions/{substitution_id}/approve",
    params(
        ("match_id" = String, Path, description = "Match ID"),
        ("substitution_id" = String, Path, description = "Substitution ID"),
    ),
    responses(
        (status = 200, description = "Approved and applying", body = DataResponse<SubstitutionResponse>),
        (status = 403, description = "Missing admin permission", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "match_lifecycle"
)]
pub async fn approve_substitution(
    State(state): State<AppState>,
    auth: AuthenticatedUser,
    perm_checker: PermissionChecker,
    headers: HeaderMap,
    Path((match_id, substitution_id)): Path<(String, String)>,
) -> ApiResult<Json<DataResponse<SubstitutionResponse>>> {
    let request_id = get_request_id(&headers);
    let substitution = load_for_match(&state, &match_id, &substitution_id).await?;
    if !is_match_admin(&state, &perm_checker, &auth, substitution.match_id).await {
        return Err(ApiError::forbidden(
            "only a tournament admin can approve substitutions",
        ));
    }
    substitution_flow::approve_and_apply(&state, substitution.id, auth.user_id)
        .await
        .map_err(ApiError::from)?;
    let substitution = state
        .match_substitution_repo
        .find_by_id(substitution.id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("substitution not found"))?;
    Ok(Json(DataResponse::new(
        describe(&state, substitution).await,
        request_id,
    )))
}

/// Reject a substitution awaiting approval (admin).
#[utoipa::path(
    post,
    path = "/v1/matches/{match_id}/substitutions/{substitution_id}/reject",
    params(
        ("match_id" = String, Path, description = "Match ID"),
        ("substitution_id" = String, Path, description = "Substitution ID"),
    ),
    responses(
        (status = 204, description = "Rejected"),
        (status = 403, description = "Missing admin permission", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "match_lifecycle"
)]
pub async fn reject_substitution(
    State(state): State<AppState>,
    auth: AuthenticatedUser,
    perm_checker: PermissionChecker,
    Path((match_id, substitution_id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let substitution = load_for_match(&state, &match_id, &substitution_id).await?;
    if !is_match_admin(&state, &perm_checker, &auth, substitution.match_id).await {
        return Err(ApiError::forbidden(
            "only a tournament admin can reject substitutions",
        ));
    }
    // An applied substitution is history — it cannot be "rejected" while
    // the roster edit stands; one whose player is already on the server
    // needs a removal instead.
    if !matches!(
        substitution.status,
        SubstitutionStatus::Pending
            | SubstitutionStatus::AwaitingApproval
            | SubstitutionStatus::Applying
    ) || substitution.in_applied_at.is_some()
    {
        return Err(ApiError::bad_request(
            "only substitutions not yet on the server can be rejected",
        ));
    }
    if !state
        .match_substitution_repo
        .set_status(
            substitution.id,
            SubstitutionStatus::Rejected,
            None,
            Some(auth.user_id),
        )
        .await
        .map_err(ApiError::from)?
    {
        return Err(ApiError::conflict(
            "the substitution reached the server (or was settled) meanwhile; reload and check",
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// A player option for the substitution picker.
#[derive(Debug, Serialize, ToSchema)]
pub struct SubstitutionPlayerOption {
    pub player_id: String,
    pub display_name: String,
    /// Players without a linked Steam ID cannot get onto the server.
    pub has_steam: bool,
}

/// One side's options.
#[derive(Debug, Serialize, ToSchema)]
pub struct SubstitutionOptionsSide {
    pub registration_id: String,
    pub participant_name: String,
    /// Players listed for the match (roster plus substitutes).
    pub active: Vec<SubstitutionPlayerOption>,
    /// Rostered players not currently listed.
    pub bench: Vec<SubstitutionPlayerOption>,
}

/// Per-side lineup options for the substitution picker.
#[utoipa::path(
    get,
    path = "/v1/matches/{match_id}/substitutions/options",
    params(("match_id" = String, Path, description = "Match ID")),
    responses(
        (status = 200, description = "Per-side options", body = DataResponse<Vec<SubstitutionOptionsSide>>),
    ),
    security(("bearer_auth" = [])),
    tag = "match_lifecycle"
)]
pub async fn substitution_options(
    State(state): State<AppState>,
    auth: AuthenticatedUser,
    perm_checker: PermissionChecker,
    headers: HeaderMap,
    Path(match_id): Path<String>,
) -> ApiResult<Json<DataResponse<Vec<SubstitutionOptionsSide>>>> {
    let request_id = get_request_id(&headers);
    let match_id = parse_match_id(&match_id)?;
    // Roster + bench enumeration is participant/admin-only (review minor).
    require_match_participant(&state, match_id, &auth, &perm_checker).await?;
    let sides = substitution_flow::substitution_options(&state, match_id)
        .await
        .map_err(ApiError::from)?;
    let option = |(id, name, has_steam): (PlayerId, String, bool)| SubstitutionPlayerOption {
        player_id: id.to_string(),
        display_name: name,
        has_steam,
    };
    let response = sides
        .into_iter()
        .map(|side| SubstitutionOptionsSide {
            registration_id: side.registration_id.to_string(),
            participant_name: side.participant_name,
            active: side.active.into_iter().map(option).collect(),
            bench: side.bench.into_iter().map(option).collect(),
        })
        .collect();
    Ok(Json(DataResponse::new(response, request_id)))
}

/// Query for the substitute search.
#[derive(Debug, Deserialize, IntoParams)]
pub struct CandidatesQuery {
    /// The side the player would join.
    pub registration_id: String,
    /// Display-name prefix (at least 2 characters).
    pub q: String,
}

/// A player the side could add.
#[derive(Debug, Serialize, ToSchema)]
pub struct SubstitutionCandidateResponse {
    pub player_id: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub has_steam: bool,
    /// On this side's season roster.
    pub rostered: bool,
    /// Why they cannot be added, if they cannot.
    pub blocked: Option<String>,
}

/// Search registered players to add as a substitute (captain / delegate /
/// admin of that side).
#[utoipa::path(
    get,
    path = "/v1/matches/{match_id}/substitutions/candidates",
    params(("match_id" = String, Path, description = "Match ID"), CandidatesQuery),
    responses(
        (status = 200, description = "Matching players", body = DataResponse<Vec<SubstitutionCandidateResponse>>),
        (status = 403, description = "Not the side's captain/delegate/admin", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "match_lifecycle"
)]
pub async fn substitution_candidates(
    State(state): State<AppState>,
    auth: AuthenticatedUser,
    perm_checker: PermissionChecker,
    headers: HeaderMap,
    Path(match_id): Path<String>,
    Query(query): Query<CandidatesQuery>,
) -> ApiResult<Json<DataResponse<Vec<SubstitutionCandidateResponse>>>> {
    let request_id = get_request_id(&headers);
    let match_id = parse_match_id(&match_id)?;
    let registration_id: TournamentRegistrationId = query
        .registration_id
        .parse()
        .map_err(|_| ApiError::bad_request("invalid registration_id"))?;
    let is_admin = is_match_admin(&state, &perm_checker, &auth, match_id).await;
    if !is_admin
        && !state
            .veto_authorization_service
            .can_act_for_registration(registration_id, auth.user_id, auth.player_id)
            .await
            .is_ok_and(substitution_flow::manages_lineup)
    {
        return Err(ApiError::forbidden(
            "only the side's captain (or a veto delegate) can search for substitutes",
        ));
    }
    let q = query.q.trim();
    if q.chars().count() < 2 {
        return Ok(Json(DataResponse::new(Vec::new(), request_id)));
    }
    let found = substitution_flow::substitution_candidates(
        &state,
        match_id,
        registration_id,
        q,
        15,
        is_admin,
    )
    .await
    .map_err(ApiError::from)?;
    let response = found
        .into_iter()
        .map(|c| SubstitutionCandidateResponse {
            player_id: c.player_id.to_string(),
            display_name: c.display_name,
            avatar_url: c.avatar_url,
            has_steam: c.has_steam,
            rostered: c.rostered,
            blocked: c.blocked,
        })
        .collect();
    Ok(Json(DataResponse::new(response, request_id)))
}
