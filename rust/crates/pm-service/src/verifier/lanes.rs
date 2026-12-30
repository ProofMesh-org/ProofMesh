//! Canonical Lean verifier lane registry (`C-040`, `C-032`) and data-only
//! delivery assembly shared by project-scoped dispatch, telemetry capacity
//! projections, deployment profiles, and read-only shadow runs.
//! Additional evidence never grants proof acceptance or selects an executable.

mod delivery;
mod registry;
pub mod runner;

pub use delivery::assemble_delivery_lean;
pub(super) use delivery::assemble_delivery_lean_observed;
pub use registry::{
    capacity_lane_for_capability, deployable_specialized_lanes, is_specialized_lean,
    lean_delivery_lane, specialized, CAPACITY_LANES, LEAN_LANES,
};
pub use runner::assemble_delivery_runner;

/// Single canonical definition of a Lean verifier lane matching
/// `contracts/verifier-lanes-v1.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaneSpec {
    pub lane: &'static str,
    pub capability: &'static str,
    pub delivery_kind: Option<&'static str>,
    pub build_tier: Option<&'static str>,
    pub capacity_lane: &'static str,
    pub deployable_specialized: bool,
    pub is_l1_family: bool,
    pub is_draft: bool,
}

pub fn build_tier(environment: &str) -> Option<&'static str> {
    match environment.rsplit_once(':') {
        Some((base, "build-l1")) if !base.is_empty() => Some("BUILD_L1"),
        Some((base, "build-l2")) if !base.is_empty() => Some("BUILD_L2"),
        _ => None,
    }
}

pub fn valid_module_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && name.split('.').all(|s| {
            let mut chars = s.bytes();
            chars.next().is_some_and(|c| c.is_ascii_alphabetic())
                && chars.all(|c| c.is_ascii_alphanumeric() || c == b'_')
        })
}

pub fn is_preflight_target(name: &str) -> bool {
    let mut parts = name.split('.');
    parts.next() == Some("Conjectures")
        && (0..2).all(|_| {
            parts.next().is_some_and(|p| {
                p.starts_with(|c: char| c.is_ascii_uppercase())
                    && p.bytes().all(|c| c.is_ascii_alphanumeric())
            })
        })
        && parts.next().is_none()
}

#[cfg(test)]
mod tests;
