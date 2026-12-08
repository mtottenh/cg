//! The one place a demo's teams are mapped to a match's registration sides.
//!
//! Used by the lineup materializer and the demo validator. See
//! [`crate::entities::demo_sides`] for the evidence and the rule.

use std::sync::Arc;

use portal_core::{DomainError, TournamentMatchId};

use crate::entities::demo::{Demo, DemoPlayer};
use crate::entities::demo_sides::{
    DemoSideFacts, DemoSidePlayer, DemoSideResolution, resolve_demo_team_sides,
};
use crate::repositories::demo_sides::DemoSideEvidenceRepository;

/// Resolves which registration side each of a demo's teams played for.
pub struct DemoSideResolver<R> {
    repo: Arc<R>,
}

impl<R> Clone for DemoSideResolver<R> {
    fn clone(&self) -> Self {
        Self {
            repo: Arc::clone(&self.repo),
        }
    }
}

impl<R: DemoSideEvidenceRepository> DemoSideResolver<R> {
    /// Create a resolver over an evidence repository.
    pub const fn new(repo: Arc<R>) -> Self {
        Self { repo }
    }

    /// Map `demo`'s teams (its `players`' labels) to `match_id`'s sides.
    /// `game_number` is the map the demo stands for, when known (it anchors
    /// roster membership in time when the demo carries no date).
    ///
    /// `None` when the match has no two participants to map to.
    pub async fn resolve(
        &self,
        match_id: TournamentMatchId,
        demo: &Demo,
        players: &[DemoPlayer],
        game_number: Option<i32>,
    ) -> Result<Option<DemoSideResolution>, DomainError> {
        let Some(facts) = self.repo.load_facts(match_id, Some(demo.id)).await? else {
            return Ok(None);
        };
        Ok(Some(resolve_with_facts(&facts, demo, players, game_number)))
    }
}

/// [`DemoSideResolver::resolve`] on already loaded facts.
///
/// A player the demo shows in no live round (warmup only) does not count
/// towards their label: a warmup team is no evidence of the match team.
#[must_use]
pub fn resolve_with_facts(
    facts: &DemoSideFacts,
    demo: &Demo,
    players: &[DemoPlayer],
    game_number: Option<i32>,
) -> DemoSideResolution {
    let demo_at = demo.metadata.as_ref().and_then(|m| m.match_date);
    let counted: Vec<DemoSidePlayer> = players
        .iter()
        .filter(|p| !p.stats.played_no_rounds())
        .map(demo_side_player)
        .collect();
    resolve_demo_team_sides(&counted, &facts.evidence(demo_at, game_number))
}

/// The resolver's view of a demo player.
#[must_use]
pub fn demo_side_player(player: &DemoPlayer) -> DemoSidePlayer {
    DemoSidePlayer {
        steam_id: player.steam_id.clone(),
        player_id: player.player_id,
        team_label: player.team_name.clone(),
    }
}
