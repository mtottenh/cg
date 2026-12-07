//! Gaming Portal server entry point.

mod telemetry;

use anyhow::Result;
use portal_api::{
    AppState, TokenConfig, spawn_delivery_task, spawn_lifecycle_task, spawn_metrics_sampler,
    spawn_server_assignment_task, spawn_timeout_warning_task, try_create_app,
};
use portal_db::{PoolConfig, create_pool};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::Notify;
use tracing::{info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[tokio::main]
async fn main() -> Result<()> {
    // Load environment variables
    dotenvy::dotenv().ok();

    // Initialize tracing
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "portal=debug,tower_http=debug".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    // Loopback Prometheus exporter (METRICS_ADDR; no-op when unset). Must
    // precede any metrics:: call so nothing lands before the recorder.
    telemetry::install_from_env();

    // Database connection
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");

    let pool_config = PoolConfig::default();
    let pool_max = pool_config.max_connections;
    let pool = create_pool(&database_url, pool_config).await?;

    // Run migrations
    info!("Running database migrations...");
    sqlx::migrate!("../../migrations").run(&pool).await?;
    info!("Migrations complete");
    telemetry::record_migrations(&pool).await;

    // JWT secret — no fallback. Missing or weak secrets must hard-fail at startup
    // so a misconfigured deployment cannot serve traffic with a known signing key.
    let jwt_secret =
        std::env::var("JWT_SECRET").map_err(|_| anyhow::anyhow!("JWT_SECRET must be set"))?;
    if jwt_secret.len() < 32 {
        anyhow::bail!(
            "JWT_SECRET must be at least 32 bytes (got {})",
            jwt_secret.len()
        );
    }

    // Token expiry configuration
    let token_config = TokenConfig {
        access_token_expiry_minutes: std::env::var("ACCESS_TOKEN_EXPIRY_MINUTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(15),
        refresh_token_expiry_minutes: std::env::var("REFRESH_TOKEN_EXPIRY_MINUTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10080), // 7 days
    };
    info!(
        "Token config: access={}min, refresh={}min",
        token_config.access_token_expiry_minutes, token_config.refresh_token_expiry_minutes
    );

    // A PORTAL_SECRETS_KEY that is set but unusable would make stored
    // webhook URLs unreadable and new ones plaintext: refuse to start.
    // Unset is fine (plaintext; development).
    portal_db::SecretBox::from_env().map_err(|e| anyhow::anyhow!("refusing to start: {e}"))?;

    // Create app state
    let state = AppState::new(pool, jwt_secret)
        .await
        .with_token_config(token_config);

    // Shutdown signalling shared between the HTTP server's
    // with_graceful_shutdown future and the background timeout task.
    let shutdown = Arc::new(Notify::new());

    // Start background tasks. We hold the JoinHandle so we can await it on
    // shutdown — previously the handle was dropped and a panic in the loop
    // would be silently swallowed.
    let timeout_handle = spawn_timeout_warning_task(state.clone(), Arc::clone(&shutdown));
    let lifecycle_handle = spawn_lifecycle_task(state.clone(), Arc::clone(&shutdown));
    let assignment_handle = spawn_server_assignment_task(state.clone(), Arc::clone(&shutdown));
    let delivery_handle = spawn_delivery_task(state.clone(), Arc::clone(&shutdown));
    let sampler_handle = spawn_metrics_sampler(state.clone(), Arc::clone(&shutdown), pool_max);

    // Keep a handle to the pool so we can drain it after the server stops.
    let pool_for_shutdown = state.db_pool.clone();

    // Create app. In release builds this fails rather than silently serving a
    // wildcard CORS policy when PORTAL_CORS_ORIGINS is unset or unparseable.
    let app = try_create_app(state)?;

    // Start server
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(3000);

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    info!("Starting server on {}", addr);

    let listener = tokio::net::TcpListener::bind(addr).await?;

    // Wait for either Ctrl-C (SIGINT) or SIGTERM, signal background tasks to
    // stop, drain in-flight requests, then close the pool.
    let shutdown_for_serve = Arc::clone(&shutdown);
    // `into_make_service_with_connect_info::<SocketAddr>()` (vs plain
    // `app` / `into_make_service`) is what populates the `ConnectInfo<SocketAddr>`
    // extension on every request. `tower_governor`'s `SmartIpKeyExtractor` needs
    // that to pull the peer IP out of the connection; without it every
    // rate-limited route returns 500 "Unable To Extract Key!".
    let server_result = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        wait_for_shutdown_signal().await;
        info!("shutdown signal received; draining in-flight requests");
        shutdown_for_serve.notify_waiters();
    })
    .await;

    if let Err(e) = server_result {
        warn!(error = %e, "axum::serve returned error during shutdown");
    }

    // Make sure the timeout task is signalled even if the server exited some
    // other way (e.g. the listener died).
    shutdown.notify_waiters();

    // Bound the wait for the background task so we don't hang shutdown if it
    // is wedged on a slow DB query.
    match tokio::time::timeout(std::time::Duration::from_secs(10), timeout_handle).await {
        Ok(Ok(())) => info!("timeout warning task exited cleanly"),
        Ok(Err(e)) => warn!(error = %e, "timeout warning task panicked"),
        Err(_) => warn!("timeout warning task did not exit within 10s; abandoning"),
    }
    match tokio::time::timeout(std::time::Duration::from_secs(10), lifecycle_handle).await {
        Ok(Ok(())) => info!("lifecycle automation task exited cleanly"),
        Ok(Err(e)) => warn!(error = %e, "lifecycle automation task panicked"),
        Err(_) => warn!("lifecycle automation task did not exit within 10s; abandoning"),
    }
    match tokio::time::timeout(std::time::Duration::from_secs(10), assignment_handle).await {
        Ok(Ok(())) => info!("server assignment task exited cleanly"),
        Ok(Err(e)) => warn!(error = %e, "server assignment task panicked"),
        Err(_) => warn!("server assignment task did not exit within 10s; abandoning"),
    }
    match tokio::time::timeout(std::time::Duration::from_secs(10), delivery_handle).await {
        Ok(Ok(())) => info!("Discord delivery task exited cleanly"),
        Ok(Err(e)) => warn!(error = %e, "Discord delivery task panicked"),
        Err(_) => warn!("Discord delivery task did not exit within 10s; abandoning"),
    }
    match tokio::time::timeout(std::time::Duration::from_secs(10), sampler_handle).await {
        Ok(Ok(())) => info!("metrics sampler exited cleanly"),
        Ok(Err(e)) => warn!(error = %e, "metrics sampler panicked"),
        Err(_) => warn!("metrics sampler did not exit within 10s; abandoning"),
    }

    info!("closing database pool");
    pool_for_shutdown.close().await;

    info!("shutdown complete");
    Ok(())
}

/// Resolves when the process is asked to terminate. SIGINT (Ctrl-C) on all
/// platforms; SIGTERM additionally on Unix. Whichever fires first wins.
async fn wait_for_shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl-C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => info!("received SIGINT"),
        () = terminate => info!("received SIGTERM"),
    }
}
