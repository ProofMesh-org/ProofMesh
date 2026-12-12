//! Pure Goldbach focus selection over a validated snapshot. The caller supplies
//! check outcomes. Selection alone never authorizes a claim or activation.

use crate::{goldbach_sync::ExternalState, GoldbachPolicyValue};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug)]
pub struct LocalTask<'a> {
    pub status: &'a str,
    pub backend: &'a str,
    pub grace_paused: bool,
    pub dispatch_enabled: bool,
    pub research_enabled: bool,
    pub selected: bool,
    pub gateway_created: bool,
    /// A gateway order in OPEN, LEASED or BUDGET_EXHAUSTED.
    pub has_live_gateway_order: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GapStatus {
    Working,
    /// Reconciliation could not confirm the detail. Skip the catalogue and
    /// gateway checks and consider only retention, as in focus_candidates.
    Unconfirmed,
    /// Temporary status failure after passing the catalogue checks.
    Unavailable,
    /// Definitively non-working or permanently rejected.
    Rejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootStatus {
    Valid,
    Unavailable,
    Invalid,
}

#[derive(Clone, Copy, Debug)]
pub struct Target<'a> {
    pub task_id: &'a str,
    pub local: Option<LocalTask<'a>>,
    pub catalogue: Option<ExternalState>,
    pub gap: GapStatus,
    pub root: RootStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Candidate<'a> {
    Ready(&'a str),
    RetainOnly(&'a str),
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Selection<'a> {
    pub candidates: Vec<Candidate<'a>>,
    /// Only local backend mismatches. Check diagnostics belong to their producer.
    pub errors: Vec<String>,
}

impl<'a> Target<'a> {
    fn candidate(&self, backend: &str, errors: &mut Vec<String>) -> Option<Candidate<'a>> {
        if let Some(task) = self.local {
            if !matches!(task.status, "ACTIVE" | "GOLDBACH_STANDBY")
                || task.grace_paused
                || !(task.dispatch_enabled || task.research_enabled)
            {
                return None;
            }
            if task.backend != backend {
                errors.push(format!(
                    "{}: local task backend differs from gateway backend",
                    self.task_id
                ));
                return None;
            }
        }

        // Python excludes missing, solved and paused entries. An unfamiliar
        // catalogue status can still have a confirmed working gap.
        if self.gap != GapStatus::Unconfirmed
            && !matches!(
                self.catalogue,
                Some(ExternalState::Open | ExternalState::Unknown)
            )
        {
            return None;
        }
        match (self.gap, self.root) {
            (GapStatus::Rejected, _) | (_, RootStatus::Invalid) => None,
            (GapStatus::Working, RootStatus::Valid) => Some(Candidate::Ready(self.task_id)),
            // activate(gap=None) also recognizes older gateways that recorded
            // creation or live orders before there were selection notes.
            _ => {
                let task = self.local?;
                (task.status == "ACTIVE"
                    && (task.selected || task.gateway_created || task.has_live_gateway_order))
                    .then_some(Candidate::RetainOnly(self.task_id))
            }
        }
    }
}

/// Select from unique configured targets in their original order (auto) or
/// the policy's ID order (manual). Apply the limit after eligibility, as in
/// goldbach_sync.apply_focus, so skipped entries leave room for replacements.
pub fn select<'a>(
    policy: &GoldbachPolicyValue,
    backend: &str,
    targets: &[Target<'a>],
) -> Selection<'a> {
    if !policy.enabled || !(1..=100).contains(&policy.focus_limit) {
        return Selection::default();
    }
    let limit = policy.focus_limit as usize;
    let mut errors = Vec::new();
    let eligible = |target: &Target<'a>| target.candidate(backend, &mut errors);
    let candidates = match policy.mode.as_str() {
        "auto" => targets.iter().filter_map(eligible).take(limit).collect(),
        "manual" => {
            let mut by_id: BTreeMap<_, _> = targets.iter().map(|t| (t.task_id, t)).collect();
            policy
                .task_ids
                .iter()
                .filter_map(|id| by_id.remove(id.as_str()))
                .filter_map(eligible)
                .take(limit)
                .collect()
        }
        _ => Vec::new(),
    };
    Selection { candidates, errors }
}

#[cfg(test)]
mod tests {
    use super::Candidate::{Ready, RetainOnly};
    use super::*;

    const ACTIVE: LocalTask<'static> = LocalTask {
        status: "ACTIVE",
        backend: "mock",
        grace_paused: false,
        dispatch_enabled: true,
        research_enabled: false,
        selected: false,
        gateway_created: false,
        has_live_gateway_order: false,
    };

    fn target(id: &str) -> Target<'_> {
        Target {
            task_id: id,
            local: None,
            catalogue: Some(ExternalState::Open),
            gap: GapStatus::Working,
            root: RootStatus::Valid,
        }
    }

    #[test]
    fn auto_keeps_target_order_and_stops_at_the_first_full_set() {
        let mut policy = GoldbachPolicyValue {
            focus_limit: 2,
            task_ids: vec!["L-a".into()],
            ..Default::default()
        };
        let mut rows = ["L-b", "L-z", "L-skip", "L-a", "L-late"].map(target);
        rows[0].local = Some(LocalTask {
            backend: "other",
            ..ACTIVE
        });
        rows[0].catalogue = None;
        rows[2].gap = GapStatus::Rejected;
        rows[4].local = rows[0].local;
        let result = select(&policy, "mock", &rows);
        assert_eq!(result.candidates, [Ready("L-z"), Ready("L-a")]);
        assert_eq!(
            result.errors,
            ["L-b: local task backend differs from gateway backend"]
        );
        policy.enabled = false;
        assert_eq!(select(&policy, "mock", &rows), Selection::default());
    }

    #[test]
    fn manual_intersects_configured_targets_in_policy_order_before_limiting() {
        let policy = GoldbachPolicyValue {
            mode: "manual".into(),
            task_ids: ["L-gone", "L-blocked", "L-z", "L-a", "L-extra"]
                .map(String::from)
                .into(),
            focus_limit: 2,
            ..Default::default()
        };
        let mut rows = ["L-other", "L-a", "L-extra", "L-z", "L-blocked"].map(target);
        rows[4].catalogue = Some(ExternalState::Solved);
        let result = select(&policy, "mock", &rows);
        assert_eq!(result.candidates, [Ready("L-z"), Ready("L-a")]);
        assert_eq!(select(&policy, "mock", &rows[..1]), Selection::default());
    }

    #[test]
    fn local_gates_precede_backend_and_allow_research_only_standby() {
        let policy = GoldbachPolicyValue::default();
        for (status, grace_paused, dispatch_enabled) in [
            ("MERGED", false, true),
            ("GOLDBACH_PROVED", false, true),
            ("ACTIVE", true, true),
            ("ACTIVE", false, false),
        ] {
            let mut t = target("L-blocked");
            t.local = Some(LocalTask {
                status,
                grace_paused,
                dispatch_enabled,
                backend: "other",
                ..ACTIVE
            });
            assert_eq!(select(&policy, "mock", &[t]), Selection::default());
        }
        let mut rows = ["L-proof", "L-research"].map(target);
        rows[0].local = Some(ACTIVE);
        rows[1].local = Some(LocalTask {
            status: "GOLDBACH_STANDBY",
            dispatch_enabled: false,
            research_enabled: true,
            ..ACTIVE
        });
        assert_eq!(
            select(&policy, "mock", &rows).candidates,
            [Ready("L-proof"), Ready("L-research")]
        );
    }

    #[test]
    fn missing_solved_and_paused_entries_are_excluded() {
        use ExternalState::*;
        let policy = GoldbachPolicyValue::default();
        let mut t = target("L-fixture");
        for state in [
            None,
            Some(Solved),
            Some(Grace),
            Some(Review),
            Some(ClosedClaims),
        ] {
            t.catalogue = state;
            assert_eq!(select(&policy, "mock", &[t]), Selection::default());
        }
        t.catalogue = Some(Unknown);
        assert_eq!(
            select(&policy, "mock", &[t]).candidates,
            [Ready("L-fixture")]
        );
    }

    #[test]
    fn only_active_prior_focus_can_keep_the_last_slot_on_temporary_failure() {
        let policy = GoldbachPolicyValue {
            focus_limit: 1,
            ..Default::default()
        };
        let mut selected = ACTIVE;
        selected.selected = true;
        let mut created = ACTIVE;
        created.gateway_created = true;
        let mut ordered = ACTIVE;
        ordered.has_live_gateway_order = true;
        let standby = LocalTask {
            status: "GOLDBACH_STANDBY",
            ..selected
        };
        for (local, expected) in [
            (Some(selected), RetainOnly("L-old")),
            (Some(created), RetainOnly("L-old")),
            (Some(ordered), RetainOnly("L-old")),
            (Some(ACTIVE), Ready("L-next")),
            (Some(standby), Ready("L-next")),
            (None, Ready("L-next")),
        ] {
            for (gap, root, state) in [
                (
                    GapStatus::Unavailable,
                    RootStatus::Valid,
                    ExternalState::Open,
                ),
                (
                    GapStatus::Working,
                    RootStatus::Unavailable,
                    ExternalState::Open,
                ),
                (
                    GapStatus::Unconfirmed,
                    RootStatus::Valid,
                    ExternalState::Solved,
                ),
            ] {
                let old = Target {
                    local,
                    gap,
                    root,
                    catalogue: Some(state),
                    ..target("L-old")
                };
                let result = select(&policy, "mock", &[old, target("L-next")]);
                assert_eq!(result.candidates, [expected], "{old:?}");
            }
        }
    }

    #[test]
    fn permanent_rejections_override_prior_focus() {
        let policy = GoldbachPolicyValue::default();
        let mut t = target("L-old");
        t.local = Some(LocalTask {
            selected: true,
            ..ACTIVE
        });
        for (gap, root, state) in [
            (GapStatus::Rejected, RootStatus::Valid, ExternalState::Open),
            (GapStatus::Working, RootStatus::Invalid, ExternalState::Open),
            (
                GapStatus::Unconfirmed,
                RootStatus::Invalid,
                ExternalState::Open,
            ),
            (
                GapStatus::Unavailable,
                RootStatus::Valid,
                ExternalState::Review,
            ),
        ] {
            t.gap = gap;
            t.root = root;
            t.catalogue = Some(state);
            assert_eq!(select(&policy, "mock", &[t]), Selection::default(), "{t:?}");
        }
    }
}
