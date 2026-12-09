//! Repository trait for the evidence that maps a demo's teams to sides.

use async_trait::async_trait;
use portal_core::{DemoId, DomainError, TournamentMatchId};

use crate::entities::demo_sides::DemoSideFacts;

/// Loads the raw facts [`DemoSideFacts::evidence`] is built from.
#[async_trait]
pub trait DemoSideEvidenceRepository: Send + Sync {
    /// The facts for `match_id`, for resolving the demo `demo_id` (which
    /// picks the reservation that uploaded it, when one did).
    ///
    /// `None` when the match does not exist or does not have both
    /// participants yet.
    async fn load_facts(
        &self,
        match_id: TournamentMatchId,
        demo_id: Option<DemoId>,
    ) -> Result<Option<DemoSideFacts>, DomainError>;
}
