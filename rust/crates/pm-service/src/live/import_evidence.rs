//! Non-blocking `ImportEvidence` snapshot backed by live external verifier
//! worker telemetry (`SEAM-07` split prepared for `T01` `C-029` wiring).

use crate::workbench::{extension_module, ImportEvidence, ImportReadiness};
use pm_domain::TaskSummaryRecord;
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::{Arc, RwLock};

/// Per-worker import availability captured from an online, ready, trusted
/// external verifier row. Workers are evaluated individually and never unioned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerImportState {
    pub mathlib: bool,
    pub modules: BTreeSet<String>,
}

/// Extract per-worker import states from normalized external verifier rows.
pub fn extract_worker_import_states(workers: &[Value]) -> Vec<WorkerImportState> {
    let mut out = Vec::new();
    for worker in workers {
        if worker["trusted"] != true
            || worker["quarantined"] == true
            || worker["online"] == false
            || worker["status"] != "ONLINE"
            || worker["ready"] == false
            || worker["probe_pending"] == true
        {
            continue;
        }
        let modules: BTreeSet<String> = worker
            .get("verified_modules")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let mathlib = worker
            .get("mathlib")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| {
                modules.contains("Mathlib")
                    || worker
                        .get("effective_kinds")
                        .and_then(Value::as_array)
                        .is_some_and(|kinds| kinds.iter().any(|k| k == "L1_MATHLIB"))
            });
        out.push(WorkerImportState { mathlib, modules });
    }
    out
}

fn worker_satisfies_import(worker: &WorkerImportState, name: &str) -> bool {
    if name == "Mathlib" || name.starts_with("Mathlib.") {
        return worker.mathlib || worker.modules.contains(name);
    }
    worker.modules.contains(name)
        || ((worker.modules.contains("Main") || worker.modules.contains("Statements"))
            && (name.starts_with("Lib.") || name.starts_with("New.")))
        || (worker.modules.contains("ResearchSupport.GRH")
            && name.starts_with("ResearchSupport.GRHSource."))
}

/// Synchronous, lock-light `ImportEvidence` implementation backed by the latest
/// asynchronously fetched `ExternalVerifierPoolClient` worker snapshot.
#[derive(Clone, Default)]
pub struct LivePoolImportEvidence {
    snapshot: Arc<RwLock<Option<Vec<WorkerImportState>>>>,
    indexed_modules: Option<Arc<BTreeSet<String>>>,
}

impl LivePoolImportEvidence {
    pub fn new(snapshot: Arc<RwLock<Option<Vec<WorkerImportState>>>>) -> Self {
        Self {
            snapshot,
            indexed_modules: None,
        }
    }

    pub fn with_indexed_modules(mut self, modules: BTreeSet<String>) -> Self {
        self.indexed_modules = Some(Arc::new(modules));
        self
    }
}

impl ImportEvidence for LivePoolImportEvidence {
    fn for_pool_sample(&self, workers: Option<&[Value]>) -> Option<Box<dyn ImportEvidence>> {
        Some(Box::new(Self {
            snapshot: Arc::new(RwLock::new(workers.map(extract_worker_import_states))),
            indexed_modules: self.indexed_modules.clone(),
        }))
    }

    fn check(&self, _task: &TaskSummaryRecord, imports: &BTreeSet<&str>) -> ImportReadiness {
        let guard = self.snapshot.read().unwrap_or_else(|e| e.into_inner());
        let environment_ready = match guard.as_ref() {
            Some(workers) if !workers.is_empty() => workers
                .iter()
                .any(|worker| imports.iter().all(|m| worker_satisfies_import(worker, m))),
            _ => false,
        };
        let signature_index_ready = match &self.indexed_modules {
            Some(indexed) => imports
                .iter()
                .copied()
                .filter(|m| extension_module(m))
                .all(|m| {
                    indexed.contains(m)
                        || (indexed.contains("ResearchSupport.GRH")
                            && m.starts_with("ResearchSupport.GRHSource."))
                        || (m == "ResearchSupport.GRH"
                            && indexed
                                .iter()
                                .any(|name| name.starts_with("ResearchSupport.GRHSource.")))
                }),
            None => environment_ready,
        };
        ImportReadiness {
            environment_ready,
            signature_index_ready,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dashboard_evidence_stays_on_its_sample_across_outage_and_recovery() {
        let rows = [json!({
            "trusted": true, "status": "ONLINE", "mathlib": true,
            "verified_modules": ["ResearchSupport.Other"],
        })];
        let shared = Arc::new(RwLock::new(Some(extract_worker_import_states(&rows))));
        let evidence =
            LivePoolImportEvidence::new(shared.clone()).with_indexed_modules(BTreeSet::new());
        let task = TaskSummaryRecord::default();
        let imports = BTreeSet::from(["Mathlib"]);
        let online = evidence.for_pool_sample(Some(&rows)).unwrap();
        *shared.write().unwrap() = None;
        assert!(online.check(&task, &imports).environment_ready);
        assert!(!evidence.check(&task, &imports).environment_ready);
        let extended = online.check(&task, &BTreeSet::from(["ResearchSupport.Other"]));
        assert!(extended.environment_ready);
        assert!(!extended.signature_index_ready);

        let unavailable = evidence.for_pool_sample(None).unwrap();
        *shared.write().unwrap() = Some(extract_worker_import_states(&rows));
        assert!(evidence.check(&task, &imports).environment_ready);
        assert!(!unavailable.check(&task, &imports).environment_ready);
        assert!(crate::workbench::BaseImportsOnly
            .for_pool_sample(None)
            .is_none());
    }

    #[test]
    fn live_pool_import_evidence_does_not_union_separate_workers() {
        let workers = extract_worker_import_states(&[
            json!({
                "worker_id": "w1",
                "trusted": true,
                "status": "ONLINE",
                "ready": true,
                "mathlib": true,
                "verified_modules": ["Foo.Bar"],
            }),
            json!({
                "worker_id": "w2",
                "trusted": true,
                "status": "ONLINE",
                "ready": true,
                "mathlib": false,
                "verified_modules": ["Baz.Qux"],
            }),
            json!({
                "worker_id": "w3",
                "trusted": false,
                "status": "ONLINE",
                "ready": true,
                "mathlib": true,
                "verified_modules": ["Foo.Bar", "Baz.Qux"],
            }),
        ]);
        assert_eq!(workers.len(), 2);

        let snap = Arc::new(RwLock::new(Some(workers)));
        let evidence = LivePoolImportEvidence::new(snap);
        let task = TaskSummaryRecord::default();

        let single = BTreeSet::from(["Mathlib.Data.Nat.Basic", "Foo.Bar"]);
        let r_single = evidence.check(&task, &single);
        assert!(r_single.environment_ready);
        assert!(r_single.signature_index_ready);

        // Split across w1 and w2: no single trusted worker has both.
        let split = BTreeSet::from(["Foo.Bar", "Baz.Qux"]);
        let r_split = evidence.check(&task, &split);
        assert!(!r_split.environment_ready);
        assert!(!r_split.signature_index_ready);
    }

    #[test]
    fn empty_or_unprimed_snapshot_fails_closed() {
        let snap = Arc::new(RwLock::new(None));
        let evidence = LivePoolImportEvidence::new(snap);
        let task = TaskSummaryRecord::default();
        let imports = BTreeSet::from(["Mathlib"]);
        let r = evidence.check(&task, &imports);
        assert!(!r.environment_ready);
        assert!(!r.signature_index_ready);
    }

    #[test]
    fn offline_flag_excluded_and_indexed_modules_supports_grh_source() {
        let workers = extract_worker_import_states(&[
            json!({
                "worker_id": "w-offline",
                "trusted": true,
                "online": false,
                "status": "ONLINE",
                "ready": true,
                "mathlib": true,
                "verified_modules": ["ResearchSupport.GRH"],
            }),
            json!({
                "worker_id": "w-online",
                "trusted": true,
                "online": true,
                "status": "ONLINE",
                "ready": true,
                "mathlib": true,
                "verified_modules": ["ResearchSupport.GRH"],
            }),
        ]);
        assert_eq!(workers.len(), 1);

        let snap = Arc::new(RwLock::new(Some(workers)));
        let evidence = LivePoolImportEvidence::new(snap).with_indexed_modules(BTreeSet::from([
            "ResearchSupport.GRHSource.Core".to_owned(),
        ]));
        let task = TaskSummaryRecord::default();

        let grh = BTreeSet::from(["ResearchSupport.GRH"]);
        let r_grh = evidence.check(&task, &grh);
        assert!(r_grh.environment_ready);
        assert!(r_grh.signature_index_ready);

        let missing = BTreeSet::from(["ResearchSupport.Other"]);
        let r_missing = evidence.check(&task, &missing);
        assert!(!r_missing.environment_ready);
        assert!(!r_missing.signature_index_ready);
    }
}
