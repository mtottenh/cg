//! Demo catalog handlers.

use crate::dto::common::DataResponse;
use crate::dto::requests::{
    AssociateDemoRequest, BatchCatalogDemosRequest, BrowseBucketQuery, BucketObjectQuery,
    CatalogDemoRequest, CategorizeDemoRequest, DemoStatusCountsQuery, DemoUploadAttemptsQuery,
    GetDemosForMatchQuery, LinkDemoToMatchRequest, ListDemosQuery, MarkDemoFailedRequest,
    MissingDemosQuery, PipelineQuery, ProcessUnlinkedDemosQuery, RequeueDiscoveredMatchesRequest,
    ResumeTrackingQuery, SetDemoNotesRequest, SetDemoVisibilityRequest, SubmitDemoStatsRequest,
    UpdateAutoLinkSettingRequest,
};
use crate::dto::responses::{
    AutoLinkSettingResponse, BatchCatalogErrorResponse, BatchCatalogResultResponse,
    BucketListingResponse, BucketObjectDownloadResponse, BucketObjectResponse, DemoBucketResponse,
    DemoDownloadResponse, DemoExtractionQueueResponse, DemoListResponse, DemoMatchLinkResponse,
    DemoMatchLinkWithDemoResponse, DemoPlayerResponse, DemoResponse, DemoStatusCountsResponse,
    DemoUploadAttemptListResponse, DemoUploadAttemptResponse, DiscoveredMatchAdminResponse,
    DiscoveredMatchQueueResponse, MissingDemoResponse, PipelineOverviewResponse,
    ProcessUnlinkedDemosResponse, RequeueDiscoveredMatchesResponse, ServerUploadsSummaryResponse,
    TRACKING_STALE_AFTER_HOURS, TrackingHealthEntryResponse, TrackingHealthSummaryResponse,
};
use crate::error::{ApiError, ApiResult};
use crate::extractors::{AuthenticatedUser, PermissionChecker};
use crate::state::DemoState;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use chrono::DateTime;
use portal_core::{
    DemoCategory, DemoId, DemoLinkType, DemoStatus, DiscoveredMatchId, EvidenceId, GameId,
    LeagueId, ScopeType, TournamentId, TournamentMatchId,
};
use portal_domain::entities::demo::{Demo, DemoFilter, DemoPlayerStats, ParsedDemoMetadata};
use portal_domain::repositories::DemoUploadAttemptRepository;
use portal_domain::services::DemoPlayerInput;
use portal_domain::services::system_settings;
use portal_domain::services::tournament::RegistrationActor;
use std::time::Duration;
use validator::Validate;

/// Extract request ID from headers.
fn get_request_id(headers: &HeaderMap) -> &str {
    headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown")
}

/// Demo-catalog MUTATIONS require the real manage permission
/// (`admin.demos.manage`, seeded to super_admin/platform_admin). `is_admin`
/// (`users.view_all`) remains only a READ override — hidden-demo visibility
/// and the pipeline dashboards.
async fn require_demos_manage(state: &DemoState, auth: &AuthenticatedUser) -> Result<(), ApiError> {
    let allowed = state
        .permission_service
        .has_permission(auth.user_id, portal_core::permissions::admin::DEMOS_MANAGE)
        .await
        .unwrap_or(false);
    if allowed {
        Ok(())
    } else {
        Err(ApiError::forbidden(
            "Missing required permission: admin.demos.manage",
        ))
    }
}

/// List demos with filtering.
#[utoipa::path(
    get,
    path = "/v1/demos",
    params(
        ("game_id" = Option<String>, Query, description = "Filter by game ID"),
        ("category" = Option<String>, Query, description = "Filter by category (uncategorized, pug, league, scrim, ignored)"),
        ("status" = Option<String>, Query, description = "Filter by status (pending, processing, ready, failed, archived)"),
        ("league_id" = Option<String>, Query, description = "Filter by league ID"),
        ("tournament_id" = Option<String>, Query, description = "Filter by tournament ID"),
        ("map_name" = Option<String>, Query, description = "Filter by map name (partial match)"),
        ("team_name" = Option<String>, Query, description = "Filter by team name (partial match)"),
        ("steam_id" = Option<String>, Query, description = "Filter by player Steam ID"),
        ("match_date_from" = Option<String>, Query, description = "Filter by match date from (ISO 8601)"),
        ("match_date_to" = Option<String>, Query, description = "Filter by match date to (ISO 8601)"),
        ("include_hidden" = Option<bool>, Query, description = "Include hidden demos (admin only)"),
        ("limit" = Option<i64>, Query, description = "Maximum results"),
        ("offset" = Option<i64>, Query, description = "Offset for pagination"),
    ),
    responses(
        (status = 200, description = "List of demos", body = DataResponse<DemoListResponse>),
        (status = 401, description = "Unauthorized", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "demos"
)]
pub async fn list_demos(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Query(query): Query<ListDemosQuery>,
) -> ApiResult<Json<DataResponse<DemoListResponse>>> {
    let request_id = get_request_id(&headers);

    // Check if user can view hidden demos
    let is_admin = state
        .permission_service
        .is_admin(auth.user_id)
        .await
        .unwrap_or(false);

    let include_hidden = query.include_hidden && is_admin;

    let filter = DemoFilter {
        game_id: query.game_id.map(GameId::from),
        category: query
            .category
            .as_ref()
            .and_then(|c| c.parse::<DemoCategory>().ok()),
        status: query
            .status
            .as_ref()
            .and_then(|s| s.parse::<DemoStatus>().ok()),
        league_id: query.league_id.map(LeagueId::from),
        tournament_id: query.tournament_id.map(TournamentId::from),
        map_name: query.map_name,
        team_name_contains: query.team_name,
        steam_id: query.steam_id,
        match_date_from: query
            .match_date_from
            .as_ref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.to_utc()),
        match_date_to: query
            .match_date_to
            .as_ref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.to_utc()),
        include_hidden,
        limit: query.limit,
        offset: query.offset,
    };

    let result = state.demo_service.list_demos(filter).await?;

    Ok(Json(DataResponse::new(
        DemoListResponse::from(result),
        request_id,
    )))
}

/// Get a demo by ID.
#[utoipa::path(
    get,
    path = "/v1/demos/{id}",
    params(
        ("id" = String, Path, description = "Demo ID"),
    ),
    responses(
        (status = 200, description = "Demo details", body = DataResponse<DemoResponse>),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Demo is not publicly visible", body = ApiError),
        (status = 404, description = "Demo not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "demos"
)]
pub async fn get_demo(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    perm: PermissionChecker,
    headers: HeaderMap,
    Path(demo_id): Path<DemoId>,
) -> ApiResult<Json<DataResponse<DemoResponse>>> {
    let request_id = get_request_id(&headers);

    let demo = state.demo_service.get_demo(demo_id).await?;
    authorize_demo_read(&state, &perm, &auth, &demo).await?;

    Ok(Json(DataResponse::new(
        DemoResponse::from(demo),
        request_id,
    )))
}

/// Get a demo with its players.
#[utoipa::path(
    get,
    path = "/v1/demos/{id}/players",
    params(
        ("id" = String, Path, description = "Demo ID"),
    ),
    responses(
        (status = 200, description = "Demo players", body = DataResponse<Vec<DemoPlayerResponse>>),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Demo is not publicly visible", body = ApiError),
        (status = 404, description = "Demo not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "demos"
)]
pub async fn get_demo_players(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    perm: PermissionChecker,
    headers: HeaderMap,
    Path(demo_id): Path<DemoId>,
) -> ApiResult<Json<DataResponse<Vec<DemoPlayerResponse>>>> {
    let request_id = get_request_id(&headers);

    let demo = state.demo_service.get_demo(demo_id).await?;
    authorize_demo_read(&state, &perm, &auth, &demo).await?;

    let players = state.demo_service.get_demo_players(demo_id).await?;
    let responses: Vec<DemoPlayerResponse> =
        players.into_iter().map(DemoPlayerResponse::from).collect();

    Ok(Json(DataResponse::new(responses, request_id)))
}

/// Catalog a new demo from S3.
#[utoipa::path(
    post,
    path = "/v1/admin/demos",
    request_body = CatalogDemoRequest,
    responses(
        (status = 201, description = "Demo cataloged", body = DataResponse<DemoResponse>),
        (status = 400, description = "Validation error", body = ApiError),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn catalog_demo(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Json(request): Json<CatalogDemoRequest>,
) -> ApiResult<(StatusCode, Json<DataResponse<DemoResponse>>)> {
    request.validate()?;
    let request_id = get_request_id(&headers);

    require_demos_manage(&state, &auth).await?;

    let result = state
        .demo_service
        .catalog_demo(
            GameId::from(request.game_id),
            request.file_name,
            request.s3_bucket,
            request.s3_key,
            request.file_size_bytes,
        )
        .await?;

    let status = if result.is_created() {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };

    Ok((
        status,
        Json(DataResponse::new(
            DemoResponse::from(result.into_demo()),
            request_id,
        )),
    ))
}

/// Categorize a demo.
#[utoipa::path(
    post,
    path = "/v1/admin/demos/{id}/categorize",
    params(
        ("id" = String, Path, description = "Demo ID"),
    ),
    request_body = CategorizeDemoRequest,
    responses(
        (status = 200, description = "Demo categorized", body = DataResponse<DemoResponse>),
        (status = 400, description = "Validation error", body = ApiError),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
        (status = 404, description = "Demo not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn categorize_demo(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Path(demo_id): Path<DemoId>,
    Json(request): Json<CategorizeDemoRequest>,
) -> ApiResult<Json<DataResponse<DemoResponse>>> {
    request.validate()?;
    let request_id = get_request_id(&headers);

    require_demos_manage(&state, &auth).await?;

    let category: DemoCategory = request
        .category
        .parse()
        .map_err(|_| ApiError::bad_request("Invalid category"))?;

    let demo = state
        .demo_service
        .categorize_demo(demo_id, category, auth.user_id)
        .await?;

    Ok(Json(DataResponse::new(
        DemoResponse::from(demo),
        request_id,
    )))
}

/// Hide or unhide a demo.
#[utoipa::path(
    post,
    path = "/v1/admin/demos/{id}/visibility",
    params(
        ("id" = String, Path, description = "Demo ID"),
    ),
    request_body = SetDemoVisibilityRequest,
    responses(
        (status = 200, description = "Visibility updated", body = DataResponse<DemoResponse>),
        (status = 400, description = "Validation error", body = ApiError),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
        (status = 404, description = "Demo not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn set_demo_visibility(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Path(demo_id): Path<DemoId>,
    Json(request): Json<SetDemoVisibilityRequest>,
) -> ApiResult<Json<DataResponse<DemoResponse>>> {
    request.validate()?;
    let request_id = get_request_id(&headers);

    require_demos_manage(&state, &auth).await?;

    let demo = state
        .demo_service
        .set_demo_visibility(demo_id, request.is_hidden, auth.user_id)
        .await?;

    Ok(Json(DataResponse::new(
        DemoResponse::from(demo),
        request_id,
    )))
}

/// P-74: requeue a failed demo for processing.
#[utoipa::path(
    post,
    path = "/v1/admin/demos/{id}/requeue",
    params(
        ("id" = String, Path, description = "Demo ID"),
    ),
    responses(
        (status = 200, description = "Demo requeued", body = DataResponse<DemoResponse>),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
        (status = 404, description = "Demo not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn requeue_demo(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Path(demo_id): Path<DemoId>,
) -> ApiResult<Json<DataResponse<DemoResponse>>> {
    let request_id = get_request_id(&headers);

    require_demos_manage(&state, &auth).await?;

    let demo = state
        .demo_service
        .requeue_demo(demo_id, auth.user_id)
        .await?;

    Ok(Json(DataResponse::new(
        DemoResponse::from(demo),
        request_id,
    )))
}

/// Associate a demo with a league/tournament.
#[utoipa::path(
    post,
    path = "/v1/admin/demos/{id}/associate",
    params(
        ("id" = String, Path, description = "Demo ID"),
    ),
    request_body = AssociateDemoRequest,
    responses(
        (status = 200, description = "Demo associated", body = DataResponse<DemoResponse>),
        (status = 400, description = "Validation error", body = ApiError),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
        (status = 404, description = "Demo not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn associate_demo(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Path(demo_id): Path<DemoId>,
    Json(request): Json<AssociateDemoRequest>,
) -> ApiResult<Json<DataResponse<DemoResponse>>> {
    request.validate()?;
    let request_id = get_request_id(&headers);

    require_demos_manage(&state, &auth).await?;

    let demo = state
        .demo_service
        .associate_demo(
            demo_id,
            request.league_id.map(LeagueId::from),
            request.tournament_id.map(TournamentId::from),
        )
        .await?;

    Ok(Json(DataResponse::new(
        DemoResponse::from(demo),
        request_id,
    )))
}

/// Link a demo to a tournament match.
///
/// Re-linking a demo already linked to the match sets or changes the link's
/// map number (`game_number`) and moves the demo's lineup rows to that map;
/// it answers 200. Several demos may share a map number (an aborted attempt
/// and the replay); re-linking to the number the link already has is a 409.
#[utoipa::path(
    post,
    path = "/v1/admin/demos/{id}/link",
    params(
        ("id" = String, Path, description = "Demo ID"),
    ),
    request_body = LinkDemoToMatchRequest,
    responses(
        (status = 200, description = "Existing link renumbered to the requested map", body = DataResponse<DemoMatchLinkResponse>),
        (status = 201, description = "Demo linked to match", body = DataResponse<DemoMatchLinkResponse>),
        (status = 400, description = "Validation error", body = ApiError),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
        (status = 404, description = "Demo not found", body = ApiError),
        (status = 409, description = "Demo already linked to this match as that map", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn link_demo_to_match(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Path(demo_id): Path<DemoId>,
    Json(request): Json<LinkDemoToMatchRequest>,
) -> ApiResult<(StatusCode, Json<DataResponse<DemoMatchLinkResponse>>)> {
    request.validate()?;
    let request_id = get_request_id(&headers);

    require_demos_manage(&state, &auth).await?;

    let link_type: DemoLinkType = request
        .link_type
        .as_deref()
        .unwrap_or("manual")
        .parse()
        .map_err(|_| ApiError::bad_request("Invalid link type"))?;

    let match_id = TournamentMatchId::from(request.match_id);
    let already_linked = state
        .demo_service
        .get_demo_links(demo_id)
        .await?
        .iter()
        .any(|l| l.match_id == match_id);
    if already_linked {
        let link = state
            .demo_service
            .renumber_link(demo_id, match_id, request.game_number)
            .await?;
        return Ok((
            StatusCode::OK,
            Json(DataResponse::new(
                DemoMatchLinkResponse::from(link),
                request_id,
            )),
        ));
    }

    let link = state
        .demo_service
        .link_to_match(
            demo_id,
            match_id,
            request.game_number,
            link_type,
            Some(auth.user_id),
        )
        .await?;

    Ok((
        StatusCode::CREATED,
        Json(DataResponse::new(
            DemoMatchLinkResponse::from(link),
            request_id,
        )),
    ))
}

/// Get demo links for a demo.
#[utoipa::path(
    get,
    path = "/v1/demos/{id}/links",
    params(
        ("id" = String, Path, description = "Demo ID"),
    ),
    responses(
        (status = 200, description = "Demo links", body = DataResponse<Vec<DemoMatchLinkResponse>>),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Demo is not publicly visible", body = ApiError),
        (status = 404, description = "Demo not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "demos"
)]
pub async fn get_demo_links(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    perm: PermissionChecker,
    headers: HeaderMap,
    Path(demo_id): Path<DemoId>,
) -> ApiResult<Json<DataResponse<Vec<DemoMatchLinkResponse>>>> {
    let request_id = get_request_id(&headers);

    let demo = state.demo_service.get_demo(demo_id).await?;
    authorize_demo_read(&state, &perm, &auth, &demo).await?;

    let links = state.demo_service.get_demo_links(demo_id).await?;
    let responses: Vec<DemoMatchLinkResponse> =
        links.into_iter().map(DemoMatchLinkResponse::from).collect();

    Ok(Json(DataResponse::new(responses, request_id)))
}

/// Get a download URL for a demo.
#[utoipa::path(
    get,
    path = "/v1/demos/{id}/download",
    params(
        ("id" = String, Path, description = "Demo ID"),
    ),
    responses(
        (status = 200, description = "Demo download info", body = DataResponse<DemoDownloadResponse>),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Demo is not publicly visible", body = ApiError),
        (status = 404, description = "Demo not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "demos"
)]
pub async fn get_demo_download(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    perm: PermissionChecker,
    headers: HeaderMap,
    Path(demo_id): Path<DemoId>,
) -> ApiResult<Json<DataResponse<DemoDownloadResponse>>> {
    let request_id = get_request_id(&headers);

    let demo = state.demo_service.get_demo(demo_id).await?;
    authorize_demo_read(&state, &perm, &auth, &demo).await?;

    // Presign against the demo's OWN bucket. This used to build a URL from
    // `cs2_demo_base_url`, which is the demo-stats PARSER host (it only
    // serves /stats/{filename} and /health) — every download 404'd. Taking
    // the bucket from the row also means legacy-bucket demos work unchanged.
    ensure_bucket_allowed(&state, &demo.s3_bucket)?;
    let download_url = state
        .object_storage
        .presign_get_attachment(
            &demo.s3_bucket,
            &demo.s3_key,
            DEMO_DOWNLOAD_TTL,
            &demo.file_name,
        )
        .await
        .map_err(|e| ApiError::internal(format!("presigning demo download failed: {e}")))?;

    Ok(Json(DataResponse::new(
        DemoDownloadResponse {
            id: demo.id.as_uuid(),
            file_name: demo.file_name,
            s3_bucket: demo.s3_bucket,
            s3_key: demo.s3_key,
            download_url,
        },
        request_id,
    )))
}

/// Lifetime of a presigned demo/object download URL.
///
/// Long enough to start a 300 MB transfer on a slow link, short enough that
/// a leaked URL is not a durable credential.
const DEMO_DOWNLOAD_TTL: Duration = Duration::from_secs(15 * 60);

/// Default page size for a bucket listing.
const BUCKET_PAGE_DEFAULT: i32 = 100;

/// Reject any bucket that is not on the configured allowlist.
///
/// THE security boundary for the explorer: the API's credentials can read
/// every bucket on the account, so a caller-supplied bucket name must never
/// reach the S3 client unchecked. Returns 404 rather than 403 so the
/// response does not confirm whether an un-allowlisted bucket exists.
fn ensure_bucket_allowed(state: &DemoState, bucket: &str) -> ApiResult<()> {
    if state
        .demo_bucket_allowlist
        .iter()
        .any(|allowed| allowed == bucket)
    {
        return Ok(());
    }
    tracing::warn!(%bucket, "rejected bucket outside the explorer allowlist");
    Err(ApiError::not_found("Bucket not found"))
}

/// Admin gate shared by the explorer endpoints.
async fn require_admin(state: &DemoState, auth: &AuthenticatedUser) -> ApiResult<()> {
    let is_admin = state
        .permission_service
        .is_admin(auth.user_id)
        .await
        .unwrap_or(false);
    if is_admin {
        Ok(())
    } else {
        Err(ApiError::forbidden("Admin access required"))
    }
}

/// List the buckets the explorer may browse.
#[utoipa::path(
    get,
    path = "/v1/admin/demos/buckets",
    responses(
        (status = 200, description = "Allowlisted buckets", body = DataResponse<Vec<DemoBucketResponse>>),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn list_demo_buckets(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
) -> ApiResult<Json<DataResponse<Vec<DemoBucketResponse>>>> {
    let request_id = get_request_id(&headers);
    require_admin(&state, &auth).await?;

    let buckets = state
        .demo_bucket_allowlist
        .iter()
        .map(|name| DemoBucketResponse {
            is_upload_target: *name == state.demo_upload_bucket,
            name: name.clone(),
        })
        .collect();

    Ok(Json(DataResponse::new(buckets, request_id)))
}

/// Browse one page of an allowlisted bucket.
///
/// Read-only: there is deliberately no write, delete or catalog action here.
#[utoipa::path(
    get,
    path = "/v1/admin/demos/buckets/{bucket}/objects",
    params(("bucket" = String, Path, description = "Bucket name"), BrowseBucketQuery),
    responses(
        (status = 200, description = "One page of objects", body = DataResponse<BucketListingResponse>),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
        (status = 404, description = "Bucket not allowlisted", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn browse_demo_bucket(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Path(bucket): Path<String>,
    Query(query): Query<BrowseBucketQuery>,
) -> ApiResult<Json<DataResponse<BucketListingResponse>>> {
    let request_id = get_request_id(&headers);
    require_admin(&state, &auth).await?;
    ensure_bucket_allowed(&state, &bucket)?;

    let prefix = query.prefix.unwrap_or_default();
    // An explicitly empty delimiter means "flat listing"; absent means "/".
    let delimiter = match query.delimiter.as_deref() {
        Some("") => None,
        Some(d) => Some(d.to_string()),
        None => Some("/".to_string()),
    };
    let limit = query.limit.unwrap_or(BUCKET_PAGE_DEFAULT).clamp(1, 1000);

    let page = state
        .object_storage
        .list_objects_page(
            &bucket,
            &prefix,
            delimiter.as_deref(),
            query.cursor.as_deref(),
            limit,
        )
        .await
        .map_err(|e| ApiError::internal(format!("listing bucket failed: {e}")))?;

    let response = BucketListingResponse {
        bucket,
        prefix,
        objects: page
            .objects
            .into_iter()
            .map(|o| BucketObjectResponse {
                key: o.key,
                size: o.size,
                last_modified: o.last_modified,
            })
            .collect(),
        common_prefixes: page.common_prefixes,
        next_cursor: page.next_cursor,
    };

    Ok(Json(DataResponse::new(response, request_id)))
}

/// Presign a time-limited download for one object in an allowlisted bucket.
#[utoipa::path(
    get,
    path = "/v1/admin/demos/buckets/{bucket}/download",
    params(("bucket" = String, Path, description = "Bucket name"), BucketObjectQuery),
    responses(
        (status = 200, description = "Presigned download URL", body = DataResponse<BucketObjectDownloadResponse>),
        (status = 400, description = "Missing or invalid key", body = ApiError),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
        (status = 404, description = "Bucket not allowlisted, or object missing", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn download_bucket_object(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Path(bucket): Path<String>,
    Query(query): Query<BucketObjectQuery>,
) -> ApiResult<Json<DataResponse<BucketObjectDownloadResponse>>> {
    let request_id = get_request_id(&headers);
    require_admin(&state, &auth).await?;
    ensure_bucket_allowed(&state, &bucket)?;

    let key = query.key.trim();
    if key.is_empty() {
        return Err(ApiError::bad_request("key is required"));
    }

    // Presigning succeeds for a key that does not exist, handing the user a
    // URL that 404s later; check first so the error arrives here instead.
    let exists = state
        .object_storage
        .object_exists(&bucket, key)
        .await
        .map_err(|e| ApiError::internal(format!("checking object failed: {e}")))?;
    if !exists {
        return Err(ApiError::not_found("Object not found"));
    }

    let download_url = state
        .object_storage
        .presign_get(&bucket, key, DEMO_DOWNLOAD_TTL)
        .await
        .map_err(|e| ApiError::internal(format!("presigning download failed: {e}")))?;

    let response = BucketObjectDownloadResponse {
        bucket,
        key: key.to_string(),
        download_url,
        expires_in_secs: DEMO_DOWNLOAD_TTL.as_secs(),
    };

    Ok(Json(DataResponse::new(response, request_id)))
}

/// Get demo status counts for admin dashboard.
///
/// Scoped to `game_id` when given; unscoped otherwise (P-144).
#[utoipa::path(
    get,
    path = "/v1/admin/demos/stats",
    params(DemoStatusCountsQuery),
    responses(
        (status = 200, description = "Demo status counts", body = DataResponse<DemoStatusCountsResponse>),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn get_demo_status_counts(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Query(query): Query<DemoStatusCountsQuery>,
) -> ApiResult<Json<DataResponse<DemoStatusCountsResponse>>> {
    let request_id = get_request_id(&headers);

    // Check admin permission
    let is_admin = state
        .permission_service
        .is_admin(auth.user_id)
        .await
        .unwrap_or(false);

    if !is_admin {
        return Err(ApiError::forbidden("Admin access required"));
    }

    let counts = state
        .demo_service
        .get_status_counts(query.game_id.map(GameId::from))
        .await?;

    let response = DemoStatusCountsResponse {
        pending: counts
            .iter()
            .find(|(s, _)| *s == DemoStatus::Pending)
            .map_or(0, |(_, c)| *c),
        processing: counts
            .iter()
            .find(|(s, _)| *s == DemoStatus::Processing)
            .map_or(0, |(_, c)| *c),
        ready: counts
            .iter()
            .find(|(s, _)| *s == DemoStatus::Ready)
            .map_or(0, |(_, c)| *c),
        failed: counts
            .iter()
            .find(|(s, _)| *s == DemoStatus::Failed)
            .map_or(0, |(_, c)| *c),
        archived: counts
            .iter()
            .find(|(s, _)| *s == DemoStatus::Archived)
            .map_or(0, |(_, c)| *c),
    };

    Ok(Json(DataResponse::new(response, request_id)))
}

/// Run the auto-link pass over demos with stats but no match links.
///
/// Bounded batch backfill: examines up to `limit` ready demos that have no
/// `demo_match_links` rows, resolves their player identities, and attempts
/// to auto-link each to a tournament match by Steam-ID overlap within a
/// time window.
#[utoipa::path(
    post,
    path = "/v1/admin/demos/process-unlinked",
    params(
        ("limit" = Option<i64>, Query, description = "Maximum number of demos to examine (default 100, max 500)"),
    ),
    responses(
        (status = 200, description = "Backfill pass results", body = DataResponse<ProcessUnlinkedDemosResponse>),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
        (status = 409, description = "Auto-linking is disabled", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn process_unlinked_demos(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Query(query): Query<ProcessUnlinkedDemosQuery>,
) -> ApiResult<Json<DataResponse<ProcessUnlinkedDemosResponse>>> {
    let request_id = get_request_id(&headers);

    require_demos_manage(&state, &auth).await?;

    if !state
        .system_settings_service
        .get_bool(system_settings::DEMO_AUTO_LINK_ENABLED, true)
        .await?
    {
        return Err(ApiError::conflict(
            "Demo auto-linking is disabled; enable it before running the backfill",
        ));
    }

    let limit = query.limit.unwrap_or(100).clamp(1, 500);

    let result = state.demo_service.process_unlinked_demos(limit).await?;

    Ok(Json(DataResponse::new(
        ProcessUnlinkedDemosResponse::from(result),
        request_id,
    )))
}

/// Get the demo auto-link setting.
///
/// When disabled, stats ingestion skips the automatic demo→match linking
/// pass and the backfill endpoint refuses to run. Manual linking and
/// evidence uploads (which link directly to their match) are unaffected.
#[utoipa::path(
    get,
    path = "/v1/admin/demos/auto-link",
    responses(
        (status = 200, description = "Current auto-link setting", body = DataResponse<AutoLinkSettingResponse>),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn get_auto_link_setting(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
) -> ApiResult<Json<DataResponse<AutoLinkSettingResponse>>> {
    let request_id = get_request_id(&headers);

    require_demos_manage(&state, &auth).await?;

    let enabled = state
        .system_settings_service
        .get_bool(system_settings::DEMO_AUTO_LINK_ENABLED, true)
        .await?;

    Ok(Json(DataResponse::new(
        AutoLinkSettingResponse { enabled },
        request_id,
    )))
}

/// Update the demo auto-link setting.
///
/// Admin kill-switch: turn off if auto-linking is misbehaving; demos then
/// only link to matches manually or via evidence uploads.
#[utoipa::path(
    put,
    path = "/v1/admin/demos/auto-link",
    request_body = UpdateAutoLinkSettingRequest,
    responses(
        (status = 200, description = "Updated auto-link setting", body = DataResponse<AutoLinkSettingResponse>),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn update_auto_link_setting(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Json(request): Json<UpdateAutoLinkSettingRequest>,
) -> ApiResult<Json<DataResponse<AutoLinkSettingResponse>>> {
    let request_id = get_request_id(&headers);

    require_demos_manage(&state, &auth).await?;

    state
        .system_settings_service
        .set_bool(system_settings::DEMO_AUTO_LINK_ENABLED, request.enabled)
        .await?;

    Ok(Json(DataResponse::new(
        AutoLinkSettingResponse {
            enabled: request.enabled,
        },
        request_id,
    )))
}

/// Get demos linked to a match.
#[utoipa::path(
    get,
    path = "/v1/matches/{match_id}/demos",
    params(
        ("match_id" = String, Path, description = "Tournament match ID"),
        ("include_stats" = Option<bool>, Query, description = "Include player stats"),
        ("game_number" = Option<i32>, Query, description = "Filter by game number"),
    ),
    responses(
        (status = 200, description = "Demos linked to the match", body = DataResponse<Vec<DemoMatchLinkWithDemoResponse>>),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 404, description = "Match not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "demos"
)]
pub async fn get_demos_for_match(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    perm: PermissionChecker,
    headers: HeaderMap,
    Path(match_id): Path<String>,
    Query(query): Query<GetDemosForMatchQuery>,
) -> ApiResult<Json<DataResponse<Vec<DemoMatchLinkWithDemoResponse>>>> {
    let request_id = get_request_id(&headers);
    let match_id = match_id
        .parse::<TournamentMatchId>()
        .map_err(|_| ApiError::bad_request("Invalid match ID"))?;

    let mut demos_with_data = state
        .demo_service
        .get_match_demos_with_data(match_id, query.include_stats, query.game_number)
        .await?;

    // Same visibility rule as `authorize_demo_read`: hidden demos are only
    // listed for tournament admins and for players who appear in the demo.
    if !perm.has_admin_override(&auth, ScopeType::Tournament).await {
        let mut visible = Vec::with_capacity(demos_with_data.len());
        for d in demos_with_data {
            if d.demo.is_visible() {
                visible.push(d);
                continue;
            }
            // `d.players` may have been stripped (include_stats=false), so
            // resolve the roster explicitly for the hidden-demo check.
            let players = state.demo_service.get_demo_players(d.demo.id).await?;
            if players.iter().any(|p| p.player_id == Some(auth.player_id)) {
                visible.push(d);
            }
        }
        demos_with_data = visible;
    }

    // P-135: name the `match_evidence` row behind each link.
    //
    // Attaching a demo writes two rows — the link, and an evidence record whose
    // `plugin_metadata.catalog_demo_id` points back at the catalog demo (both
    // `link_demo` and `link_discovered_evidence`'s catalog branch stamp it).
    // Detaching goes through `DELETE .../evidence/{evidence_id}`, which removes
    // both. Until this join existed the pairing lived only in the frontend's
    // memory from the link call, so after a reload the unlink sent no request
    // at all and reported success anyway.
    let evidence_by_demo = evidence_ids_by_demo(&state, match_id).await?;

    let responses: Vec<DemoMatchLinkWithDemoResponse> = demos_with_data
        .into_iter()
        .map(|d| {
            let evidence_id = evidence_by_demo
                .get(&(d.demo.id, d.link.game_number))
                .copied();
            DemoMatchLinkWithDemoResponse::from_domain(
                d.link,
                d.demo,
                d.players,
                query.include_stats,
                evidence_id,
            )
        })
        .collect();

    Ok(Json(DataResponse::new(responses, request_id)))
}

/// Map each (catalogued demo, game) pair on this match to the evidence row
/// that references it, so a demo link can be detached by the id the DELETE
/// route takes.
///
/// Keyed by demo **and** game number (P-203): keying by demo alone collapsed
/// a demo linked to two games of one series to a single entry, so both links
/// reported the same evidence id and Unlink on one row deleted the other's
/// evidence — P-159's defect class living server-side. Both link paths stamp
/// the same `game_number` onto the link and its evidence row, so the pair
/// resolves exactly; an evidence row that doesn't match any link's pair maps
/// to nothing, which renders as "no unlink target" rather than a wrong one.
///
/// Deliberately reads the match's evidence *unfiltered by source* — the pairing
/// is a fact about the data, not about which rows a particular listing chooses
/// to show — and skips rows with no `catalog_demo_id` (uploads, linked URLs),
/// which have no demo to pair with.
async fn evidence_ids_by_demo(
    state: &DemoState,
    match_id: TournamentMatchId,
) -> ApiResult<std::collections::HashMap<(portal_core::DemoId, Option<i32>), uuid::Uuid>> {
    let evidence = state.evidence_service.get_match_evidence(match_id).await?;
    Ok(evidence
        .into_iter()
        .filter_map(|e| {
            let demo_id = e
                .plugin_metadata
                .get("catalog_demo_id")
                .and_then(serde_json::Value::as_str)?
                .parse::<portal_core::DemoId>()
                .ok()?;
            Some(((demo_id, e.game_number), e.id.as_uuid()))
        })
        .collect())
}

/// Detach a demo from a match (admin only).
///
/// Removes the `demo_match_link` **and** the `match_evidence` row that names
/// the same demo, because they are one fact: "this demo is evidence for this
/// match". See the body for why (P-158).
#[utoipa::path(
    delete,
    path = "/v1/admin/demos/{demo_id}/link/{match_id}",
    params(
        ("demo_id" = String, Path, description = "Demo ID"),
        ("match_id" = String, Path, description = "Match ID to unlink from"),
    ),
    responses(
        (status = 204, description = "Demo detached from the match (link and evidence row)"),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
        (status = 404, description = "Link not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn unlink_demo_from_match(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    Path((demo_id, match_id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    require_demos_manage(&state, &auth).await?;

    let demo_id = demo_id
        .parse::<DemoId>()
        .map_err(|_| ApiError::bad_request("Invalid demo ID"))?;
    let match_id = match_id
        .parse::<TournamentMatchId>()
        .map_err(|_| ApiError::bad_request("Invalid match ID"))?;

    // P-158: this used to delete the link and nothing else.
    //
    // Attaching a catalogued demo to a match writes TWO rows — the
    // `demo_match_link` and a `match_evidence` row stamped with the demo's id
    // (`link_discovered` and `link_demo` both do it) — and the product has two
    // buttons both labelled "Unlink", one per row. `DELETE
    // /v1/matches/{id}/evidence/{id}` removed both; this one removed only the
    // link, so after an admin pressed it the Evidence Records table still
    // listed the demo as evidence for the match it had just been detached from.
    // The operator could not tell which of the two things they had done, and
    // during a dispute that is the difference between "this demo is evidence"
    // and "it isn't".
    //
    // So both delete paths now maintain the pair, and in the same order: the
    // link (the pointer) goes first, then the evidence row. A failure between
    // them leaves an evidence row with no link — visible and harmless — rather
    // than a link pointing at a deleted evidence row, which is the corruption
    // P-157 names.
    // This route detaches the demo from the match as a whole — every game's
    // link goes — so collect the paired evidence row of EVERY game the demo
    // was linked to (the map is keyed (demo, game) since P-203).
    let evidence_ids: Vec<uuid::Uuid> = evidence_ids_by_demo(&state, match_id)
        .await?
        .into_iter()
        .filter(|((paired_demo, _game), _)| *paired_demo == demo_id)
        .map(|(_, evidence_id)| evidence_id)
        .collect();

    state
        .demo_service
        .unlink_from_match(demo_id, match_id)
        .await?;

    for evidence_id in evidence_ids {
        // `require_demos_manage` above is the authorization for this route, so
        // the evidence service is told the caller is acting as an admin.
        state
            .evidence_service
            .delete_evidence(
                EvidenceId::from(evidence_id),
                RegistrationActor::new(auth.user_id, auth.player_id),
                true,
            )
            .await?;
    }

    Ok(StatusCode::NO_CONTENT)
}

// =============================================================================
// BATCH INGESTION ENDPOINTS
// =============================================================================

/// Batch catalog demos from S3.
///
/// Catalogs up to 500 demos at once. Idempotent — re-cataloging returns existing demos.
#[utoipa::path(
    post,
    path = "/v1/admin/demos/batch",
    request_body = BatchCatalogDemosRequest,
    responses(
        (status = 200, description = "Batch catalog result", body = DataResponse<BatchCatalogResultResponse>),
        (status = 400, description = "Validation error", body = ApiError),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn batch_catalog_demos(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Json(request): Json<BatchCatalogDemosRequest>,
) -> ApiResult<Json<DataResponse<BatchCatalogResultResponse>>> {
    request.validate()?;
    let request_id = get_request_id(&headers);

    require_demos_manage(&state, &auth).await?;

    let game_id = GameId::from(request.game_id);
    let mut created = Vec::new();
    let mut existing = Vec::new();
    let mut errors = Vec::new();

    for entry in request.demos {
        match state
            .demo_service
            .catalog_demo(
                game_id,
                entry.file_name,
                entry.s3_bucket,
                entry.s3_key.clone(),
                entry.file_size_bytes,
            )
            .await
        {
            Ok(result) => {
                if result.is_created() {
                    created.push(DemoResponse::from(result.into_demo()));
                } else {
                    existing.push(DemoResponse::from(result.into_demo()));
                }
            }
            Err(e) => {
                errors.push(BatchCatalogErrorResponse {
                    s3_key: entry.s3_key,
                    error: e.to_string(),
                });
            }
        }
    }

    Ok(Json(DataResponse::new(
        BatchCatalogResultResponse {
            created,
            existing,
            errors,
        },
        request_id,
    )))
}

/// Submit parsed stats for a demo.
///
/// Game-agnostic: common metadata is typed, game-specific stats live in JSON blobs.
/// For CS2 demos, typed player stats (kills, deaths, etc.) are extracted from the
/// per-player `stats` JSON. For other games, typed columns default to zero.
///
/// Idempotent: replaces existing player entries on re-submission.
#[utoipa::path(
    post,
    path = "/v1/admin/demos/{id}/stats",
    params(
        ("id" = String, Path, description = "Demo ID"),
    ),
    request_body = SubmitDemoStatsRequest,
    responses(
        (status = 200, description = "Demo stats saved", body = DataResponse<DemoResponse>),
        (status = 400, description = "Validation error", body = ApiError),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
        (status = 404, description = "Demo not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn submit_demo_stats(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Path(demo_id): Path<DemoId>,
    Json(request): Json<SubmitDemoStatsRequest>,
) -> ApiResult<Json<DataResponse<DemoResponse>>> {
    request.validate()?;
    let request_id = get_request_id(&headers);

    require_demos_manage(&state, &auth).await?;

    // Look up the demo to get its game_id
    let demo = state.demo_service.get_demo(demo_id).await?;

    // Check if this is a CS2 game (by looking up plugin_id)
    let is_cs2 = state
        .game_repo
        .find_by_id(demo.game_id.as_uuid())
        .await
        .ok()
        .flatten()
        .is_some_and(|g| g.plugin_id == "cs2");

    // Parse match_date
    let match_date = request
        .match_date
        .as_ref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.to_utc());

    // Build domain metadata
    let metadata = ParsedDemoMetadata {
        map_name: request.map_name.unwrap_or_default(),
        match_date,
        team1_name: request.team1_name.unwrap_or_default(),
        team2_name: request.team2_name.unwrap_or_default(),
        team1_score: request.team1_score.unwrap_or(0),
        team2_score: request.team2_score.unwrap_or(0),
        total_rounds: request.total_rounds.unwrap_or(0),
        duration_seconds: request.duration_seconds,
    };

    // Convert players
    let players: Vec<DemoPlayerInput> = request
        .players
        .into_iter()
        .map(|p| {
            let stats = if is_cs2 {
                extract_cs2_player_stats(&p.stats)
            } else {
                DemoPlayerStats::default()
            };
            DemoPlayerInput {
                steam_id: p.steam_id,
                player_name: p.player_name,
                team_name: p.team_name,
                stats,
            }
        })
        .collect();

    let raw_stats = request.raw_stats.clone();
    // Auto-link kill-switch: a settings read failure must not block
    // ingestion, so fall back to enabled.
    let auto_link = state
        .system_settings_service
        .get_bool(system_settings::DEMO_AUTO_LINK_ENABLED, true)
        .await
        .unwrap_or(true);
    let demo = state
        .demo_service
        .save_demo_stats(demo_id, metadata, request.raw_stats, players, auto_link)
        .await?;

    // Project EAV stat facts from the raw stats via the game plugin.
    // Non-fatal: the canonical stats are already persisted.
    extract_and_store_stat_facts(
        &state.game_repo,
        &state.plugin_manager,
        &state.demo_stats_repo,
        demo_id,
        demo.game_id,
        &raw_stats,
    )
    .await;

    Ok(Json(DataResponse::new(
        DemoResponse::from(demo),
        request_id,
    )))
}

/// Extract EAV stat facts from a demo's raw stats JSON through the game's
/// plugin and replace the demo's `demo_player_stats` rows.
///
/// Best-effort by design: fact rows are a derived projection of the
/// already-persisted `stats_json`, so any failure here is logged and
/// swallowed — stats ingestion must never fail because of it. Player
/// identities are resolved in SQL inside `replace_for_demo`.
pub(crate) async fn extract_and_store_stat_facts(
    game_repo: &portal_db::GameRepository,
    plugin_manager: &portal_plugins::PluginManager,
    demo_stats_repo: &portal_db::PgDemoPlayerStatsRepository,
    demo_id: DemoId,
    game_id: GameId,
    raw_stats: &serde_json::Value,
) {
    use portal_domain::repositories::{
        CURRENT_EXTRACTOR_VERSION, DemoPlayerStatsRepository, DemoStatFact,
    };

    let plugin_id = match game_repo.find_by_id(game_id.as_uuid()).await {
        Ok(Some(game)) => game.plugin_id,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(demo_id = %demo_id, error = %e, "Stat-fact extraction: game lookup failed");
            return;
        }
    };
    let Some(plugin) = plugin_manager.get(&plugin_id) else {
        return;
    };
    let Some(tournament_plugin) = plugin.as_tournament_plugin() else {
        return;
    };

    let facts: Vec<DemoStatFact> = tournament_plugin
        .extract_stat_facts(raw_stats)
        .into_iter()
        .map(|f| DemoStatFact {
            steam_id: f.steam_id,
            player_id: None,
            stat_key: f.stat_key,
            value: f.value,
        })
        .collect();

    match demo_stats_repo
        .replace_for_demo(demo_id, CURRENT_EXTRACTOR_VERSION, facts)
        .await
    {
        Ok(inserted) => {
            tracing::debug!(demo_id = %demo_id, inserted, "Extracted demo stat facts");
        }
        Err(e) => {
            tracing::warn!(demo_id = %demo_id, error = %e, "Failed to store demo stat facts");
        }
    }
}

/// Mark a demo's stats processing as failed.
#[utoipa::path(
    post,
    path = "/v1/admin/demos/{id}/stats-failed",
    params(
        ("id" = String, Path, description = "Demo ID"),
    ),
    request_body = MarkDemoFailedRequest,
    responses(
        (status = 200, description = "Demo marked as failed", body = DataResponse<DemoResponse>),
        (status = 400, description = "Validation error", body = ApiError),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
        (status = 404, description = "Demo not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn mark_demo_stats_failed(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Path(demo_id): Path<DemoId>,
    Json(request): Json<MarkDemoFailedRequest>,
) -> ApiResult<Json<DataResponse<DemoResponse>>> {
    request.validate()?;
    let request_id = get_request_id(&headers);

    require_demos_manage(&state, &auth).await?;

    let demo = state
        .demo_service
        .mark_stats_failed(demo_id, &request.error)
        .await?;

    Ok(Json(DataResponse::new(
        DemoResponse::from(demo),
        request_id,
    )))
}

/// Delete a demo (admin only).
#[utoipa::path(
    delete,
    path = "/v1/admin/demos/{id}",
    params(
        ("id" = String, Path, description = "Demo ID"),
    ),
    responses(
        (status = 204, description = "Demo deleted"),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
        (status = 404, description = "Demo not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn delete_demo(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    Path(demo_id): Path<DemoId>,
) -> ApiResult<StatusCode> {
    require_demos_manage(&state, &auth).await?;

    state.demo_service.delete_demo(demo_id).await?;

    Ok(StatusCode::NO_CONTENT)
}

/// Set admin notes on a demo (admin only).
#[utoipa::path(
    patch,
    path = "/v1/admin/demos/{id}/notes",
    params(
        ("id" = String, Path, description = "Demo ID"),
    ),
    request_body = SetDemoNotesRequest,
    responses(
        (status = 200, description = "Notes updated", body = DataResponse<DemoResponse>),
        (status = 400, description = "Validation error", body = ApiError),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
        (status = 404, description = "Demo not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn set_demo_notes(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Path(demo_id): Path<DemoId>,
    Json(request): Json<SetDemoNotesRequest>,
) -> ApiResult<Json<DataResponse<DemoResponse>>> {
    request.validate()?;
    let request_id = get_request_id(&headers);

    require_demos_manage(&state, &auth).await?;

    let demo = state
        .demo_service
        .set_admin_notes(demo_id, request.notes)
        .await?;

    Ok(Json(DataResponse::new(
        DemoResponse::from(demo),
        request_id,
    )))
}

// =============================================================================
// INGESTION PIPELINE — ADMIN READ SURFACES (P-73)
// =============================================================================
//
// Everything upstream of the demo catalog runs through `routes/internal.rs`,
// which is `X-API-Key`-authenticated service-to-service plumbing and is
// deliberately absent from the public spec. Before these three endpoints the
// portal had no view of any of it: `AdminDemosPage` started at the
// *catalogued* demo, so a poller that stopped polling, a token Valve had
// revoked, or an enricher stuck in a retry loop were all invisible — and
// since ingestion is what supplies player ratings, that failure propagated
// silently into seeding and league entry gates (P-68).
//
// These are READS of the same tables, JWT-authenticated and gated on the same
// `users.view_all` view permission as `get_demo_status_counts`. The internal
// key routes are NOT exposed to the browser.

/// Read gate for the pipeline dashboards.
///
/// Deliberately the *view* gate (`users.view_all`, i.e. moderator and up) and
/// not `admin.demos.manage`: seeing that ingestion has stalled is a
/// monitoring job, and the same split already governs
/// `get_demo_status_counts`. Every mutation on this page (the backfill, the
/// rating override) keeps its own stricter gate.
async fn require_pipeline_view(
    state: &DemoState,
    auth: &AuthenticatedUser,
) -> Result<(), ApiError> {
    let is_admin = state
        .permission_service
        .is_admin(auth.user_id)
        .await
        .unwrap_or(false);

    if is_admin {
        Ok(())
    } else {
        Err(ApiError::forbidden("Admin access required"))
    }
}

/// Resolve an optional `game` query value (slug or UUID) to a `GameId`.
///
/// `None` means "all games". An unknown slug is a 404 rather than a silent
/// all-games read — an operator filtering to a typo'd game must not be shown
/// the unfiltered pipeline and conclude it is healthy.
async fn resolve_pipeline_game(
    state: &DemoState,
    game: Option<&str>,
) -> ApiResult<Option<(GameId, String)>> {
    let Some(game) = game.map(str::trim).filter(|g| !g.is_empty()) else {
        return Ok(None);
    };

    let found = if let Ok(uuid) = game.parse::<uuid::Uuid>() {
        state
            .game_repo
            .find_by_id(uuid)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
    } else {
        state
            .game_repo
            .find_by_slug(game)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
    };

    let found = found.ok_or_else(|| ApiError::not_found(format!("Game not found: {game}")))?;
    Ok(Some((GameId::from(found.id), found.slug)))
}

/// Look up a queue count by status name, defaulting to zero.
fn queue_count(counts: &[(String, i64)], status: &str) -> i64 {
    counts
        .iter()
        .find(|(s, _)| s == status)
        .map_or(0, |(_, c)| *c)
}

/// End-to-end ingestion pipeline health (admin).
///
/// One read covering all three stages — Steam tracking tokens → the
/// discovered-match queue → the demo catalog — so a zero downstream with a
/// healthy upstream localises where ingestion stopped.
#[utoipa::path(
    get,
    path = "/v1/admin/pipeline/overview",
    params(PipelineQuery),
    responses(
        (status = 200, description = "Pipeline health", body = DataResponse<PipelineOverviewResponse>),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
        (status = 404, description = "Game not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn get_pipeline_overview(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Query(query): Query<PipelineQuery>,
) -> ApiResult<Json<DataResponse<PipelineOverviewResponse>>> {
    let request_id = get_request_id(&headers);

    require_pipeline_view(&state, &auth).await?;

    let game = resolve_pipeline_game(&state, query.game.as_deref()).await?;
    let game_id = game.as_ref().map(|(id, _)| *id);
    let game_slug = game.map(|(_, slug)| slug);

    let tracking = state
        .steam_tracking_service
        .health_summary(game_id, TRACKING_STALE_AFTER_HOURS)
        .await?;

    let queue = state
        .discovered_match_service
        .count_by_status(game_id)
        .await?;
    let retry_exhausted = state
        .discovered_match_service
        .count_retry_exhausted(game_id)
        .await?;
    let demo_stage = state
        .discovered_match_service
        .count_by_demo_status(game_id)
        .await?;

    // P-144: these used to be global — the count query carried no game filter —
    // while everything beside them on this response (tracking health, the
    // discovered-match queue) is scoped by `game_id`. So selecting CS2 in the
    // pipeline view narrowed two of the three stages and silently left the third
    // as a cross-game total, which is worse than no filter: the view exists to
    // localise where ingestion stopped, and a stage that counts other games'
    // demos cannot do that.
    let demo_counts = state.demo_service.get_status_counts(game_id).await?;

    let auto_link_enabled = state
        .system_settings_service
        .get_bool(system_settings::DEMO_AUTO_LINK_ENABLED, true)
        .await?;

    // Server route: deliberately unscoped by `game` (see the DTO).
    let server_uploads = state
        .demo_upload_attempt_repo
        .summary(chrono::Utc::now())
        .await?;

    let response = PipelineOverviewResponse {
        game_slug,
        tracking: TrackingHealthSummaryResponse::from_summary(tracking, TRACKING_STALE_AFTER_HOURS),
        discovered_matches: DiscoveredMatchQueueResponse {
            pending: queue_count(&queue, "pending"),
            enriching: queue_count(&queue, "enriching"),
            enriched: queue_count(&queue, "enriched"),
            failed: queue_count(&queue, "failed"),
            retry_exhausted,
        },
        demo_extraction: DemoExtractionQueueResponse {
            pending: queue_count(&demo_stage, "pending"),
            succeeded: queue_count(&demo_stage, "succeeded"),
            empty: queue_count(&demo_stage, "empty"),
            unavailable: queue_count(&demo_stage, "unavailable"),
            failed: queue_count(&demo_stage, "failed"),
            not_applicable: queue_count(&demo_stage, "not_applicable"),
        },
        demos: DemoStatusCountsResponse {
            pending: demo_counts
                .iter()
                .find(|(s, _)| *s == DemoStatus::Pending)
                .map_or(0, |(_, c)| *c),
            processing: demo_counts
                .iter()
                .find(|(s, _)| *s == DemoStatus::Processing)
                .map_or(0, |(_, c)| *c),
            ready: demo_counts
                .iter()
                .find(|(s, _)| *s == DemoStatus::Ready)
                .map_or(0, |(_, c)| *c),
            failed: demo_counts
                .iter()
                .find(|(s, _)| *s == DemoStatus::Failed)
                .map_or(0, |(_, c)| *c),
            archived: demo_counts
                .iter()
                .find(|(s, _)| *s == DemoStatus::Archived)
                .map_or(0, |(_, c)| *c),
        },
        server_uploads: ServerUploadsSummaryResponse::from(server_uploads),
        auto_link_enabled,
    };

    Ok(Json(DataResponse::new(response, request_id)))
}

/// MatchZy demo upload attempts, newest first (admin).
///
/// Every request to `POST /v1/gameserver/demos` leaves one row, refusals
/// included — MatchZy never retries and reports nothing, so this is the only
/// place a refused or failed upload shows up outside the logs. Keyset-paged
/// on `received_at`: pass `next_before` back as `before`.
#[utoipa::path(
    get,
    path = "/v1/admin/pipeline/uploads",
    params(DemoUploadAttemptsQuery),
    responses(
        (status = 200, description = "Upload attempts", body = DataResponse<DemoUploadAttemptListResponse>),
        (status = 400, description = "Invalid filter", body = ApiError),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn list_pipeline_uploads(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Query(query): Query<DemoUploadAttemptsQuery>,
) -> ApiResult<Json<DataResponse<DemoUploadAttemptListResponse>>> {
    let request_id = get_request_id(&headers);

    require_pipeline_view(&state, &auth).await?;

    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let rows = state
        .demo_upload_attempt_repo
        .list(portal_domain::repositories::DemoUploadAttemptFilter {
            server_id: query.server_id.map(portal_core::ids::GameServerId::from),
            outcome: query.outcome,
            demo_id: query.demo_id.map(DemoId::from),
            before: query.before,
            limit,
        })
        .await?;

    // A full page may have more behind it; a short one is the end.
    let next_before = if i64::try_from(rows.len()).unwrap_or(i64::MAX) >= limit {
        rows.last().map(|r| r.attempt.received_at)
    } else {
        None
    };
    let response = DemoUploadAttemptListResponse {
        attempts: rows
            .into_iter()
            .map(DemoUploadAttemptResponse::from)
            .collect(),
        next_before,
    };

    Ok(Json(DataResponse::new(response, request_id)))
}

/// Finished server matches whose demo never arrived (admin).
///
/// The failure that matters most and that nothing else reports: a
/// reservation completed more than 30 minutes ago (within the last 14 days)
/// with neither a demo linked to its match nor a stored upload carrying its
/// MatchZy id. Newest completed first; the same predicate as the overview's
/// `server_uploads.missing`.
#[utoipa::path(
    get,
    path = "/v1/admin/pipeline/uploads/missing",
    params(MissingDemosQuery),
    responses(
        (status = 200, description = "Matches missing a demo", body = DataResponse<Vec<MissingDemoResponse>>),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn list_pipeline_missing_uploads(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Query(query): Query<MissingDemosQuery>,
) -> ApiResult<Json<DataResponse<Vec<MissingDemoResponse>>>> {
    let request_id = get_request_id(&headers);

    require_pipeline_view(&state, &auth).await?;

    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let missing = state
        .demo_upload_attempt_repo
        .list_missing(chrono::Utc::now(), limit)
        .await?;

    Ok(Json(DataResponse::new(
        missing.into_iter().map(MissingDemoResponse::from).collect(),
        request_id,
    )))
}

/// Steam tracking-token health, worst first (admin).
///
/// The tokens are the head of the pipeline: one that stops polling stops that
/// player's matches, ratings and demos with no other symptom.
#[utoipa::path(
    get,
    path = "/v1/admin/pipeline/tracking",
    params(PipelineQuery),
    responses(
        (status = 200, description = "Tracking token health", body = DataResponse<Vec<TrackingHealthEntryResponse>>),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
        (status = 404, description = "Game not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn list_pipeline_tracking(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Query(query): Query<PipelineQuery>,
) -> ApiResult<Json<DataResponse<Vec<TrackingHealthEntryResponse>>>> {
    let request_id = get_request_id(&headers);

    require_pipeline_view(&state, &auth).await?;

    let game_id = resolve_pipeline_game(&state, query.game.as_deref())
        .await?
        .map(|(id, _)| id);
    let limit = query.limit.unwrap_or(25).clamp(1, 200);

    let entries = state
        .steam_tracking_service
        .list_health(game_id, limit)
        .await?;

    let responses: Vec<TrackingHealthEntryResponse> = entries
        .into_iter()
        .map(TrackingHealthEntryResponse::from)
        .collect();

    Ok(Json(DataResponse::new(responses, request_id)))
}

/// Resume a paused or backing-off tracking entry (admin).
///
/// The operator escape hatch. Until this existed, an entry parked by the old
/// `poll_errors >= 10` cliff could only be recovered with a hand-written
/// UPDATE against production, because nothing in the system could bring the
/// counter back down.
///
/// Pass `reset_cursor=true` for a `cursor_invalid` pause: Steam is rejecting
/// the stored share code, so resuming without dropping it just reproduces the
/// same 412 on the next poll. The player then re-supplies a recent share code
/// to restart the walk.
#[utoipa::path(
    post,
    path = "/v1/admin/pipeline/tracking/{id}/resume",
    params(
        ("id" = String, Path, description = "Steam tracking entry ID"),
        ("reset_cursor" = Option<bool>, Query, description = "Also clear the stored share-code cursor"),
    ),
    responses(
        (status = 200, description = "Entry resumed", body = DataResponse<TrackingHealthEntryResponse>),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
        (status = 404, description = "Tracking entry not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn resume_pipeline_tracking(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<ResumeTrackingQuery>,
) -> ApiResult<Json<DataResponse<TrackingHealthEntryResponse>>> {
    let request_id = get_request_id(&headers);

    // A mutation, so the real manage permission — not the read-only
    // pipeline-view override.
    require_demos_manage(&state, &auth).await?;

    let tracking_id: portal_core::SteamTrackingId = id
        .parse()
        .map_err(|_| ApiError::bad_request("Invalid tracking ID"))?;

    let resumed = state
        .steam_tracking_service
        .resume(tracking_id, query.reset_cursor)
        .await?;

    // Re-read through the health projection so the response matches what the
    // list endpoint shows, rather than being a second, subtly different shape.
    let entry = state
        .steam_tracking_service
        .list_health(Some(resumed.game_id), 500)
        .await?
        .into_iter()
        .find(|e| e.id == tracking_id)
        .ok_or_else(|| ApiError::not_found("Tracking entry not found"))?;

    Ok(Json(DataResponse::new(
        TrackingHealthEntryResponse::from(entry),
        request_id,
    )))
}

/// The discovered-match queue, newest first (admin).
///
/// Filter by `status=failed` for the enrichment-failure list, which is the
/// only place the enricher's error strings are visible outside the logs.
#[utoipa::path(
    get,
    path = "/v1/admin/pipeline/discovered-matches",
    params(PipelineQuery),
    responses(
        (status = 200, description = "Discovered matches", body = DataResponse<Vec<DiscoveredMatchAdminResponse>>),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
        (status = 404, description = "Game not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn list_pipeline_discovered_matches(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Query(query): Query<PipelineQuery>,
) -> ApiResult<Json<DataResponse<Vec<DiscoveredMatchAdminResponse>>>> {
    let request_id = get_request_id(&headers);

    require_pipeline_view(&state, &auth).await?;

    let game_id = resolve_pipeline_game(&state, query.game.as_deref())
        .await?
        .map(|(id, _)| id);
    let limit = query.limit.unwrap_or(25).clamp(1, 200);

    let status = query
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(status) = status {
        // The column is an enum; an unrecognised value would come back as an
        // empty list and read as "queue is clear".
        const KNOWN: [&str; 4] = ["pending", "enriching", "enriched", "failed"];
        if !KNOWN.contains(&status) {
            return Err(ApiError::bad_request(format!(
                "Unknown discovered-match status: {status}"
            )));
        }
    }

    let matches = state
        .discovered_match_service
        .list_for_admin(game_id, status, limit)
        .await?;

    let responses: Vec<DiscoveredMatchAdminResponse> = matches
        .into_iter()
        .map(DiscoveredMatchAdminResponse::from)
        .collect();

    Ok(Json(DataResponse::new(responses, request_id)))
}

/// Return failed discovered matches to the enrichment queue (admin).
///
/// The repair for a worker that spent retry budgets on something that was
/// never the match's fault — a dead Steam websocket reported as a per-match
/// GC failure, which filled this queue with matches recorded as having failed
/// enrichment when nothing had ever been asked of Valve. A match whose budget
/// is spent is excluded from the enricher's queue by design, so without this
/// the only way back is SQL against production.
#[utoipa::path(
    post,
    path = "/v1/admin/pipeline/discovered-matches/requeue",
    request_body = RequeueDiscoveredMatchesRequest,
    responses(
        (status = 200, description = "Matches requeued", body = DataResponse<RequeueDiscoveredMatchesResponse>),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
        (status = 404, description = "Game not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn requeue_pipeline_discovered_matches(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Json(req): Json<RequeueDiscoveredMatchesRequest>,
) -> ApiResult<Json<DataResponse<RequeueDiscoveredMatchesResponse>>> {
    let request_id = get_request_id(&headers);

    require_demos_manage(&state, &auth).await?;

    let game_id = resolve_pipeline_game(&state, req.game.as_deref())
        .await?
        .map(|(id, _)| id);

    let requeued = state
        .discovered_match_service
        .requeue_failed(game_id, req.only_exhausted)
        .await?;

    Ok(Json(DataResponse::new(
        RequeueDiscoveredMatchesResponse { requeued },
        request_id,
    )))
}

/// Return one discovered match to the enrichment queue (admin).
#[utoipa::path(
    post,
    path = "/v1/admin/pipeline/discovered-matches/{id}/requeue",
    params(
        ("id" = String, Path, description = "Discovered match ID"),
    ),
    responses(
        (status = 200, description = "Match requeued", body = DataResponse<DiscoveredMatchAdminResponse>),
        (status = 401, description = "Unauthorized", body = ApiError),
        (status = 403, description = "Admin access required", body = ApiError),
        (status = 404, description = "Discovered match not found", body = ApiError),
    ),
    security(("bearer_auth" = [])),
    tag = "admin"
)]
pub async fn requeue_pipeline_discovered_match(
    State(state): State<DemoState>,
    auth: AuthenticatedUser,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<DataResponse<DiscoveredMatchAdminResponse>>> {
    let request_id = get_request_id(&headers);

    require_demos_manage(&state, &auth).await?;

    let match_id: DiscoveredMatchId = id
        .parse()
        .map_err(|_| ApiError::bad_request("Invalid discovered match ID"))?;

    let requeued = state.discovered_match_service.requeue_one(match_id).await?;

    Ok(Json(DataResponse::new(
        DiscoveredMatchAdminResponse::from(requeued),
        request_id,
    )))
}

// =============================================================================
// HELPER FUNCTIONS
// =============================================================================

/// Require that the caller is allowed to read `demo`.
///
/// Visibility rules:
/// - Any admin holding `admin.tournaments.manage_any` sees all demos.
/// - A publicly visible demo (`!is_hidden` and a visible category) is
///   readable by every authenticated user.
/// - Otherwise, the caller must appear as a linked player on the demo —
///   i.e. a `demo_players` row with `player_id = auth.player_id`.
///
/// Prior to this check, `get_demo` / `get_demo_players` / `get_demo_links`
/// / `get_demo_download` would return any demo by ID with no gate. That
/// leaked stats and download coordinates for hidden/private demos.
async fn authorize_demo_read(
    state: &DemoState,
    perm: &PermissionChecker,
    auth: &AuthenticatedUser,
    demo: &Demo,
) -> ApiResult<()> {
    if perm.has_admin_override(auth, ScopeType::Tournament).await {
        return Ok(());
    }

    if demo.is_visible() {
        return Ok(());
    }

    let players = state.demo_service.get_demo_players(demo.id).await?;
    if players.iter().any(|p| p.player_id == Some(auth.player_id)) {
        return Ok(());
    }

    Err(ApiError::forbidden("Demo is not publicly visible"))
}

/// Extract typed CS2 player stats from a game-specific JSON blob.
///
/// When the blob carries the player's own `rounds_played` (demo-stats schema
/// 4+), ADR is recomputed as `damage / rounds_played` (0 for 0 rounds) rather
/// than trusting the submitted `adr`; without it the submitted `adr` (over
/// the map's rounds) is kept.
pub fn extract_cs2_player_stats(stats_json: &serde_json::Value) -> DemoPlayerStats {
    let damage = stats_json["damage"].as_i64().unwrap_or(0) as i32;
    let rounds_played = stats_json["rounds_played"]
        .as_i64()
        .and_then(|n| i32::try_from(n).ok())
        .filter(|n| *n >= 0);
    let adr = match rounds_played {
        Some(n) if n > 0 => f64::from(damage) / f64::from(n),
        Some(_) => 0.0,
        None => stats_json["adr"].as_f64().unwrap_or(0.0),
    };
    DemoPlayerStats {
        kills: stats_json["kills"].as_i64().unwrap_or(0) as i32,
        deaths: stats_json["deaths"].as_i64().unwrap_or(0) as i32,
        assists: stats_json["assists"].as_i64().unwrap_or(0) as i32,
        damage,
        adr,
        headshot_kills: stats_json["headshot_kills"].as_i64().unwrap_or(0) as i32,
        hs_percentage: stats_json["hs_percentage"].as_f64().unwrap_or(0.0),
        rounds_played,
    }
}
