//! Discord adapter for the Gaming Portal.
//!
//! Infrastructure only: no axum, no database. `portal-api` wires it into the
//! notification delivery worker.

pub mod escape;

pub use escape::{escape_markdown, truncate};
