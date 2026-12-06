//! Orchestration: scan S3 → catalog → fetch and submit stats.

use anyhow::Result;
use tracing::{debug, error, info, warn};

use crate::api_client::{BatchCatalogRequest, CatalogDemoEntry, PortalApiClient};
use crate::config::ScannerConfig;
use crate::s3_scanner;
use crate::stats_converter;

/// Scan S3 for new demo files, catalog them, and fetch stats.
pub async fn scan_and_process(
    s3_client: &aws_sdk_s3::Client,
    api_client: &PortalApiClient,
    demo_client: &portal_plugins::Cs2DemoClient,
    config: &ScannerConfig,
) -> Result<()> {
    // 1. List demo files from S3
    let objects =
        match s3_scanner::list_demo_files(s3_client, &config.s3_bucket, &config.s3_prefix).await {
            Ok(objects) => objects,
            Err(e) => {
                metrics::counter!("portal_scanner_s3_errors_total").increment(1);
                return Err(e);
            }
        };
    metrics::counter!("portal_scanner_objects_seen_total").increment(objects.len() as u64);

    if objects.is_empty() {
        debug!("No demo files found in S3");
        return Ok(());
    }

    debug!(count = objects.len(), "Found demo files in S3");

    // 2. Batch catalog (up to 500 at a time)
    for chunk in objects.chunks(500) {
        let demos: Vec<CatalogDemoEntry> = chunk
            .iter()
            .map(|obj| {
                let file_name = obj.key.rsplit('/').next().unwrap_or(&obj.key).to_string();
                CatalogDemoEntry {
                    file_name,
                    s3_bucket: config.s3_bucket.clone(),
                    s3_key: obj.key.clone(),
                    file_size_bytes: Some(obj.size),
                }
            })
            .collect();

        let request = BatchCatalogRequest {
            game_id: config.game_id.clone(),
            demos,
        };

        match api_client.batch_catalog(&request).await {
            Ok(result) => {
                metrics::counter!("portal_scanner_objects_new_total")
                    .increment(result.created.len() as u64);
                metrics::counter!("portal_scanner_registered_total", "outcome" => "ok")
                    .increment(1);
                if !result.created.is_empty() || !result.errors.is_empty() {
                    info!(
                        created = result.created.len(),
                        existing = result.existing.len(),
                        errors = result.errors.len(),
                        "Batch catalog complete"
                    );
                }

                // 3. Fetch stats for newly created demos
                for demo in &result.created {
                    if let Err(e) =
                        fetch_and_submit_stats(api_client, demo_client, &demo.id, &demo.file_name)
                            .await
                    {
                        warn!(
                            demo_id = %demo.id,
                            file_name = %demo.file_name,
                            error = %e,
                            "Failed to fetch stats for new demo"
                        );
                    }
                }

                for err in &result.errors {
                    warn!(s3_key = %err.s3_key, error = %err.error, "Catalog error");
                }
            }
            Err(e) => {
                metrics::counter!("portal_scanner_registered_total", "outcome" => "error")
                    .increment(1);
                error!(error = %e, "Batch catalog failed");
            }
        }
    }

    Ok(())
}

/// Process pending demos that previously failed stats fetching.
pub async fn process_pending(
    api_client: &PortalApiClient,
    demo_client: &portal_plugins::Cs2DemoClient,
) -> Result<()> {
    let pending = api_client.get_pending_demos(50).await?;
    metrics::gauge!("portal_scanner_pending_demos").set(pending.len() as f64);

    if pending.is_empty() {
        return Ok(());
    }

    info!(count = pending.len(), "Processing pending demos");

    for demo in &pending {
        // demo-stats names its output after the object's basename and we look
        // it up by file name: if they differ the lookup 404s forever. That is
        // how MatchZy uploads used to be stored (UUID keys), so say it loudly.
        if let Some(key) = &demo.s3_key {
            let key_name = key.rsplit('/').next().unwrap_or(key);
            if key_name != demo.file_name {
                warn!(
                    demo_id = %demo.id,
                    file_name = %demo.file_name,
                    s3_key = %key,
                    "Demo file name differs from its object name; demo-stats will never \
                     publish stats under the name we look up"
                );
            }
        }
        match fetch_and_submit_stats(api_client, demo_client, &demo.id, &demo.file_name).await {
            Ok(StatsOutcome::NotYetParsed) => {
                let age = demo
                    .discovered_at
                    .map(|at| chrono::Utc::now().signed_duration_since(at));
                if age.is_some_and(|age| age > chrono::Duration::minutes(STALE_PENDING_MINUTES)) {
                    warn!(
                        demo_id = %demo.id,
                        file_name = %demo.file_name,
                        s3_key = ?demo.s3_key,
                        pending_minutes = age.map(|a| a.num_minutes()),
                        url = %demo_client.get_stats_url(stats_name(&demo.file_name)),
                        "Demo still has no stats; check demo-stats parsed it under this name"
                    );
                    metrics::counter!("portal_scanner_stale_pending_demos_total").increment(1);
                }
            }
            Ok(StatsOutcome::Submitted) => {}
            Err(e) => warn!(
                demo_id = %demo.id,
                file_name = %demo.file_name,
                error = %e,
                "Failed to fetch stats for pending demo"
            ),
        }
    }

    Ok(())
}

/// A demo pending longer than this with no stats is logged at warn: parsing
/// takes a minute or two, so an hour means something is wrong.
const STALE_PENDING_MINUTES: i64 = 60;

/// What a stats fetch that did not error came to.
enum StatsOutcome {
    /// Stats were submitted, or the failure was recorded on the demo.
    Submitted,
    /// demo-stats has nothing under this name yet.
    NotYetParsed,
}

/// The name demo-stats publishes stats under: the file name without
/// `.dem.bz2` / `.dem`.
fn stats_name(file_name: &str) -> &str {
    file_name.trim_end_matches(".bz2").trim_end_matches(".dem")
}

/// Fetch demo stats from the external service and submit to the portal API.
async fn fetch_and_submit_stats(
    api_client: &PortalApiClient,
    demo_client: &portal_plugins::Cs2DemoClient,
    demo_id: &str,
    file_name: &str,
) -> Result<StatsOutcome> {
    let stats_name = stats_name(file_name);

    let stats_url = demo_client.get_stats_url(stats_name);
    debug!(demo_id, file_name, url = %stats_url, "Fetching demo stats");

    match demo_client.get_demo_stats(stats_name).await {
        Ok(stats) => {
            // demo-stats could not tick-sample (some) rounds and credited
            // every player with them: rounds_played / ADR may be inflated.
            if let Some(source) = stats
                .rounds_played_source
                .as_deref()
                .filter(|s| *s != "sampled")
            {
                warn!(
                    demo_id,
                    file_name,
                    rounds_played_source = source,
                    fallback_rounds = ?stats.rounds_played_fallback_rounds,
                    "Demo stats credit some rounds to every player (team sampling fell back)"
                );
            }
            let request = stats_converter::convert_stats(&stats);
            api_client.submit_stats(demo_id, &request).await?;
            info!(demo_id, file_name, map = %stats.map, "Stats submitted");
            Ok(StatsOutcome::Submitted)
        }
        Err(portal_plugins::PluginError::NotFound(_)) => {
            info!(
                demo_id,
                file_name, url = %stats_url, "Demo stats not yet available (not parsed)"
            );
            // Don't mark as failed — stats service may not have parsed it yet
            Ok(StatsOutcome::NotYetParsed)
        }
        Err(e) => {
            let err_msg = format!("Stats fetch failed: {e}");
            warn!(demo_id, file_name, error = %e, "Stats fetch failed");
            api_client.mark_stats_failed(demo_id, &err_msg).await?;
            Ok(StatsOutcome::Submitted)
        }
    }
}
