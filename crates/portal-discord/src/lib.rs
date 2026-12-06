//! Discord adapter for the Gaming Portal.
//!
//! Infrastructure only: no axum, no database. `portal-api` wires it into the
//! notification delivery worker.

pub mod escape;
pub mod ratelimit;
pub mod render;
pub mod webhook;

pub use escape::{escape_markdown, truncate};
pub use ratelimit::{LimitScope, RateLimitHeaders, RateLimiter};
pub use render::{ChannelPost, channel_message, test_message};
pub use webhook::{SendOutcome, WebhookClient};
