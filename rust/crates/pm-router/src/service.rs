//! Service boundaries consumed by the router.
//!
//! `pm-router` must stay free of storage drivers and HTTP clients, so every
//! Phase 1 read route, metrics route, Phase 3 MCP route, and
//! Phase 4 Planner control-plane route is expressed here as an object-safe
//! trait implemented in the composition root (`pm-host`).

mod account;
mod control;
mod read;

pub use account::{AccountControlService, UnwiredAccountControlService};
pub use control::{McpControlService, PlannerControlService, SettingsControlService};
pub use read::{MetricsService, ReadService};
