//! Player win/loss record reconciliation.
//!
//! Profile counters (matches played, wins, losses, draws, streaks, first and
//! last match) are derived from the per-match ledger. `reconcile` rewrites
//! the ledger rows of matches from their current lineups and results and
//! recomputes every affected player; with `--dry-run` it does the same in a
//! transaction it rolls back, printing what would change.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use portal_core::TournamentMatchId;
use portal_db::{PgPlayerMatchRecordRepository, PgPool};
use portal_domain::entities::player_match_record::{PlayerRecord, PlayerRecordChange};
use portal_domain::services::MatchRecordService;
use serde::Serialize;
use std::sync::Arc;
use tabled::Tabled;
use uuid::Uuid;

use crate::output::{OutputFormat, info, output_list, success};

/// Player record commands.
#[derive(Args)]
pub struct RecordsCommand {
    #[command(subcommand)]
    command: RecordsSubcommand,
}

#[derive(Subcommand)]
enum RecordsSubcommand {
    /// Reconcile matches' player records with their lineups and results
    Reconcile {
        /// A match to reconcile (repeatable)
        #[arg(long = "match")]
        matches: Vec<Uuid>,
        /// Every completed match, and every match with ledger rows
        #[arg(long, conflicts_with = "matches")]
        all: bool,
        /// Report what would change; write nothing
        #[arg(long)]
        dry_run: bool,
        /// List players whose record would not change too
        #[arg(long)]
        show_unchanged: bool,
    },
}

/// One player's record, before and after.
#[derive(Debug, Serialize, Tabled)]
struct RecordDiffRow {
    #[tabled(rename = "Player")]
    player: String,
    #[tabled(rename = "Game")]
    game: String,
    #[tabled(rename = "Now P/W/L/D")]
    before: String,
    #[tabled(rename = "Reconciled P/W/L/D")]
    after: String,
    #[tabled(rename = "Now streak/best")]
    before_streak: String,
    #[tabled(rename = "Reconciled streak/best")]
    after_streak: String,
    #[tabled(rename = "Changes")]
    changed: bool,
}

fn record(r: &PlayerRecord) -> String {
    format!("{}/{}/{}/{}", r.matches_played, r.wins, r.losses, r.draws)
}

fn streak(r: &PlayerRecord) -> String {
    format!("{}/{}", r.win_streak, r.best_win_streak)
}

impl RecordsCommand {
    /// Run the command.
    pub async fn execute(&self, pool: &PgPool, format: OutputFormat) -> Result<()> {
        let service =
            MatchRecordService::new(Arc::new(PgPlayerMatchRecordRepository::new(pool.clone())));
        match &self.command {
            RecordsSubcommand::Reconcile {
                matches,
                all,
                dry_run,
                show_unchanged,
            } => {
                let ids: Vec<TournamentMatchId> = if *all {
                    service
                        .list_reconcilable_matches()
                        .await
                        .context("listing matches")?
                } else if matches.is_empty() {
                    bail!("name a match with --match, or pass --all");
                } else {
                    matches
                        .iter()
                        .copied()
                        .map(TournamentMatchId::from)
                        .collect()
                };
                // Each match commits in its own transaction; a dry run runs
                // them all in one it rolls back, so it shows the combined
                // effect on players in several matches.
                let results = service
                    .reconcile_matches(&ids, *dry_run)
                    .await
                    .context("reconciling")?;

                // Each player's record before the first match touched it and
                // after the last.
                let mut players: BTreeMap<(Uuid, Uuid), PlayerRecordChange> = BTreeMap::new();
                for r in &results {
                    let id = r.match_id.map(|m| m.to_string()).unwrap_or_default();
                    if r.left_alone {
                        info(&format!("match {id}: under dispute, left alone"));
                    } else if r.added + r.changed + r.removed > 0 {
                        info(&format!(
                            "match {id}: {} added, {} changed, {} removed",
                            r.added, r.changed, r.removed
                        ));
                    }
                    for change in &r.players {
                        players
                            .entry((change.player_id.as_uuid(), change.game_id.as_uuid()))
                            .and_modify(|c| c.after = change.after)
                            .or_insert_with(|| change.clone());
                    }
                }

                let names = player_names(pool, players.keys().map(|k| k.0).collect()).await?;
                let rows: Vec<RecordDiffRow> = players
                    .values()
                    .filter(|c| *show_unchanged || c.changed())
                    .map(|c| RecordDiffRow {
                        player: names
                            .get(&c.player_id.as_uuid())
                            .cloned()
                            .unwrap_or_else(|| c.player_id.to_string()),
                        game: c.game_id.to_string(),
                        before: record(&c.before),
                        after: record(&c.after),
                        before_streak: streak(&c.before),
                        after_streak: streak(&c.after),
                        changed: c.changed(),
                    })
                    .collect();
                output_list(&rows, format)?;
                let changed = players.values().filter(|c| c.changed()).count();
                if *dry_run {
                    info(&format!(
                        "dry run: {} match(es), {changed} player record(s) would change; nothing written",
                        results.len()
                    ));
                } else {
                    success(&format!(
                        "reconciled {} match(es); {changed} player record(s) changed",
                        results.len()
                    ));
                }
                Ok(())
            }
        }
    }
}

async fn player_names(pool: &PgPool, ids: Vec<Uuid>) -> Result<BTreeMap<Uuid, String>> {
    let rows: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id, display_name FROM players WHERE id = ANY($1)")
            .bind(&ids)
            .fetch_all(pool)
            .await
            .context("loading player names")?;
    Ok(rows.into_iter().collect())
}
