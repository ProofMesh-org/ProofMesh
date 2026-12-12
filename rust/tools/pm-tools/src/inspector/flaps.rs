//! Legacy state histories. Only hashed entity IDs and fixed vocabulary leave this module.
use pm_domain::CHECKPOINT_SCHEMA;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum State {
    Known(&'static str),
    Other([u8; 32]),
}
impl State {
    fn from_label(s: &str) -> Self {
        const KNOWN: &[&str] = &[
            "ACTIVE",
            "GOLDBACH_STANDBY",
            "GOLDBACH_PROVED",
            "MERGED",
            "PREFLIGHT_PASSED",
            "OPEN",
            "LEASED",
            "DECOMPOSED",
            "VERIFIED",
            "NEEDS_REPLAN",
            "PRUNED",
            "FAILED",
            "FAILED:pending",
            "QUEUED",
            "CLAIMED",
            "RUNNING",
            "DONE",
            "FAILED_FALSE",
        ];
        match KNOWN.iter().find(|label| **label == s) {
            Some(label) => Self::Known(label),
            None => Self::Other(Sha256::digest(s.as_bytes()).into()),
        }
    }
    fn display(self) -> &'static str {
        match self {
            Self::Known(label) => label,
            Self::Other(_) => "other",
        }
    }
}
pub(super) fn safe_state(s: &str) -> &'static str {
    State::from_label(s).display()
}
struct Transition {
    at: u64,
    before: Option<State>,
    after: State,
}
#[derive(Default)]
pub(super) struct StateFlaps {
    histories: BTreeMap<(&'static str, String), Vec<Transition>>,
    legacy_rows: u64,
    normalized_rows: u64,
    transitions: u64,
    limit: Option<u64>,
    pub(super) omitted: u64,
}
impl StateFlaps {
    pub(super) fn bounded(limit: u64) -> Self {
        Self {
            limit: Some(limit),
            ..Self::default()
        }
    }
    pub(super) fn observe(&mut self, raw: &Value, normalized: &Value) {
        if raw["schema"] != CHECKPOINT_SCHEMA {
            self.normalized_rows += 1;
            return;
        }
        self.legacy_rows += 1;
        let Some(after) = raw["after_state"].as_str().filter(|s| !s.is_empty()) else {
            return;
        };
        let before = raw["before_state"].as_str().filter(|s| !s.is_empty());
        let stage = raw["stage"].as_str().unwrap_or_default();
        let (kind, id_field) = if stage == "gb.task.transition" {
            ("goldbach_task", "task_id")
        } else if stage.starts_with("mcp.") && before.is_some() && before != Some(after) {
            ("node", "node_id")
        } else {
            return;
        };
        let Some(id) = normalized[id_field].as_str() else {
            return;
        };
        if self.limit.is_some_and(|limit| self.transitions >= limit) {
            self.omitted += 1;
            return;
        }
        self.transitions += 1;
        self.histories
            .entry((kind, id.to_owned()))
            .or_default()
            .push(Transition {
                at: normalized["source_ms"]
                    .as_u64()
                    .expect("validated source time"),
                before: before.map(State::from_label),
                after: State::from_label(after),
            });
    }
    pub(super) fn finish(self) -> (Value, Value) {
        let mut findings = Vec::new();
        for ((kind, id), mut transitions) in self.histories {
            // Stable order preserves the scanner visitation order for simultaneous events.
            transitions.sort_by_key(|t| t.at);
            let mut seen = BTreeSet::new();
            let mut sequence = Vec::new();
            let mut revisits = 0;
            if let Some(first) = transitions[0].before {
                seen.insert(first);
                sequence.push(first.display());
            }
            for t in transitions {
                if !seen.insert(t.after) {
                    revisits += 1;
                }
                if sequence.len() < 12 {
                    sequence.push(t.after.display());
                }
            }
            if revisits >= 2 {
                findings.push(json!({"entity_kind":kind,"entity_id":id,"role":if kind=="node"{"prover"}else{"goldbach"},"revisits":revisits,"sequence":sequence}));
            }
        }
        (
            json!(findings),
            json!({"v1_rows":self.legacy_rows,"transitions":self.transitions,"normalized_v2_rows_excluded":self.normalized_rows}),
        )
    }
}
