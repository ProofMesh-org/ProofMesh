use super::LaneSpec;

/// Authoritative 8-lane Lean verifier registry (asserted 1-to-1 against
/// `contracts/verifier-lanes-v1.json` in unit tests).
pub const LEAN_LANES: &[LaneSpec] = &[
    LaneSpec {
        lane: "L1",
        capability: "lean4:l1",
        delivery_kind: Some("leaf_proof"),
        build_tier: None,
        capacity_lane: "L1",
        deployable_specialized: false,
        is_l1_family: true,
        is_draft: false,
    },
    LaneSpec {
        lane: "L1_GLUE",
        capability: "lean4:l1-glue",
        delivery_kind: Some("decomposition"),
        build_tier: None,
        capacity_lane: "L1",
        deployable_specialized: false,
        is_l1_family: true,
        is_draft: false,
    },
    LaneSpec {
        lane: "L1_MATHLIB",
        capability: "lean4:l1-draft",
        delivery_kind: None,
        build_tier: None,
        capacity_lane: "L1_MATHLIB",
        deployable_specialized: false,
        is_l1_family: true,
        is_draft: true,
    },
    LaneSpec {
        lane: "AXIOMS",
        capability: "lean4:axioms",
        delivery_kind: Some("audit"),
        build_tier: None,
        capacity_lane: "AXIOMS",
        deployable_specialized: true,
        is_l1_family: false,
        is_draft: false,
    },
    LaneSpec {
        lane: "L2",
        capability: "lean4:l2",
        delivery_kind: Some("preflight"),
        build_tier: None,
        capacity_lane: "L2",
        deployable_specialized: true,
        is_l1_family: false,
        is_draft: false,
    },
    LaneSpec {
        lane: "BUILD_L1",
        capability: "lean4:module-build",
        delivery_kind: Some("module_build"),
        build_tier: Some("build-l1"),
        capacity_lane: "BUILD_L1",
        deployable_specialized: true,
        is_l1_family: false,
        is_draft: false,
    },
    LaneSpec {
        lane: "BUILD_L2",
        capability: "lean4:module-build",
        delivery_kind: Some("module_build"),
        build_tier: Some("build-l2"),
        capacity_lane: "BUILD_L2",
        deployable_specialized: true,
        is_l1_family: false,
        is_draft: false,
    },
    LaneSpec {
        lane: "CERTIFICATE",
        capability: "lean4:certificate",
        delivery_kind: Some("certificate"),
        build_tier: None,
        capacity_lane: "CERTIFICATE",
        deployable_specialized: true,
        is_l1_family: false,
        is_draft: false,
    },
];

/// Seven telemetry capacity buckets exposed by `GET /api/verifiers`.
pub const CAPACITY_LANES: [&str; 7] = [
    "L1",
    "L2",
    "AXIOMS",
    "L1_MATHLIB",
    "BUILD_L1",
    "BUILD_L2",
    "CERTIFICATE",
];

/// Look up a non-draft Lean delivery lane by canonical lane name
/// (`L1`, `L1_GLUE`, `AXIOMS`, `L2`, `BUILD_L1`, `BUILD_L2`, `CERTIFICATE`).
pub fn lean_delivery_lane(name: &str) -> Option<&'static LaneSpec> {
    LEAN_LANES
        .iter()
        .find(|spec| spec.lane == name && !spec.is_draft)
}

/// The five deployable specialized Lean queues (`AXIOMS`, `L2`, `BUILD_L1`,
/// `BUILD_L2`, `CERTIFICATE`), preserving the 5-queue keyfile contract in
/// `verifier_deploy`.
pub fn deployable_specialized_lanes() -> impl Iterator<Item = &'static LaneSpec> {
    LEAN_LANES.iter().filter(|spec| spec.deployable_specialized)
}

/// True iff `cap` is a registered specialized Lean capability
/// (`lean4:axioms`, `lean4:l2`, `lean4:module-build`, `lean4:certificate`)
/// that requires project-scoped configuration (distinct from L1 family and
/// from non-`lean4:*` runner lanes).
pub fn is_specialized_lean(cap: &str) -> bool {
    LEAN_LANES
        .iter()
        .any(|spec| spec.deployable_specialized && spec.capability == cap)
}

/// Backwards-compatible alias for [`is_specialized_lean`].
pub fn specialized(cap: &str) -> bool {
    is_specialized_lean(cap)
}

/// Map a capability string to its telemetry capacity lane when unambiguous.
/// Returns `None` for `lean4:module-build` (which spans `BUILD_L1` and
/// `BUILD_L2` and requires `effective_kinds`) and for unknown capabilities.
pub fn capacity_lane_for_capability(cap: &str) -> Option<&'static str> {
    let mut found: Option<&'static str> = None;
    for spec in LEAN_LANES.iter().filter(|spec| spec.capability == cap) {
        match found {
            None => found = Some(spec.capacity_lane),
            Some(prev) if prev == spec.capacity_lane => {}
            Some(_) => return None,
        }
    }
    found
}
