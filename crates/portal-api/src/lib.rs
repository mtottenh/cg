#![allow(missing_docs)]
//! HTTP API layer for the Gaming Portal.
//!
//! This crate provides:
//! - Request/Response DTOs (separate from domain and DB types)
//! - Axum route handlers
//! - Middleware (auth, RBAC, etc.)
//! - `OpenAPI` documentation with utoipa
//!
//! ## Architecture
//!
//! The API layer uses strict type separation:
//!
//! - **Request DTOs**: Input validation via `validator`
//! - **Response DTOs**: Output formatting via `serde` and `ToSchema`
//! - **Mappers**: `From`/`TryFrom` implementations for type conversion
//!
//! All endpoints are documented with `#[utoipa::path]` attributes.

pub mod adapters;
pub mod admin_rescue;
pub mod app;
pub mod background;
pub mod dto;
pub mod error;
pub mod extractors;
pub mod game_server_flow;
pub mod game_server_password;
pub mod game_server_updates;
pub mod handlers;
pub mod middleware;
pub mod notifications;
pub mod observability;
pub mod openapi;
pub mod pug_flow;
pub mod result_settlement;
pub mod routes;
pub mod series_recovery;
pub mod state;
pub mod steam_openid;
pub mod steam_workshop;
pub mod substitution_flow;
pub mod websocket;

pub use app::{AppConfigError, create_app, try_create_app};
pub use background::spawn_lifecycle_task;
pub use game_server_flow::spawn_server_assignment_task;
pub use notifications::spawn_delivery_task;
pub use observability::spawn_metrics_sampler;
pub use state::{
    AdminState, AppState, AuthState, AvailabilityState, BanState, DemoState, DisputeState,
    EvidenceState, ForfeitState, GamesState, InternalState, LeagueTeamState, LeaguesState,
    PlayerState, ProgressionState, ResultReviewState, ResultState, RolesState, SteamTrackingState,
    TokenConfig, TournamentState, UploadsState, UsersState, VetoDelegatesState, VetoState,
    VetoWsState,
};
pub use websocket::spawn_timeout_warning_task;
