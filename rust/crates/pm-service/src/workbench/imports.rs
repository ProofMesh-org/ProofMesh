use pm_domain::TaskSummaryRecord;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};

fn base_import(name: &str) -> bool {
    name == "Mathlib" || name.starts_with("Mathlib.")
}

pub(crate) fn extension_module(name: &str) -> bool {
    !base_import(name)
        && name.len() <= 256
        && name.split('.').all(|part| {
            let mut chars = part.bytes();
            chars.next().is_some_and(|b| b.is_ascii_alphabetic())
                && chars.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
}

/// The Host supplies its current verifier coverage and task-specific signature index.
/// Evaluate the complete import set together: two different workers may each carry
/// a module without either worker being able to elaborate the node.
#[derive(Clone, Copy)]
pub struct ImportReadiness {
    pub environment_ready: bool,
    pub signature_index_ready: bool,
}

pub trait ImportEvidence: Send + Sync {
    fn check(&self, task: &TaskSummaryRecord, imports: &BTreeSet<&str>) -> ImportReadiness;
    /// Pool-backed evidence can pin one dashboard response to its own worker sample.
    /// Other evidence providers keep their existing task-specific coverage.
    fn for_pool_sample(&self, _workers: Option<&[Value]>) -> Option<Box<dyn ImportEvidence>> {
        None
    }
    /// An absent inventory cannot establish that a module is unavailable.
    fn has_inventory(&self, _task: &TaskSummaryRecord) -> bool {
        true
    }
    /// The host can supply a more specific audited-module or overlay lookup error.
    fn environment_blocker(&self, _task: &TaskSummaryRecord, imports: &BTreeSet<&str>) -> String {
        let required: Vec<_> = imports
            .iter()
            .copied()
            .filter(|m| *m != "Mathlib" && !m.starts_with("Mathlib."))
            .collect();
        let mut reason = "No compatible online authoritative L1 verifier".to_owned();
        if !required.is_empty() {
            reason.push_str(" for required imports: ");
            reason.push_str(&required.join(", "));
        }
        reason
    }
    fn signature_index_revision(&self, _task: &TaskSummaryRecord) -> Option<&str> {
        None
    }
}

/// A snapshot resolved by the host for one task's pinned versions and overlays.
/// `local_compiler` selects the local compiler. Each remote entry describes one eligible
/// worker; their inventories must never be unioned to satisfy a single import set.
#[derive(Default)]
pub struct TaskImportCoverage {
    pub local_compiler: bool,
    pub worker_modules: Vec<BTreeSet<String>>,
    pub indexed_modules: BTreeSet<String>,
    pub signature_index_revision: Option<String>,
}

impl ImportEvidence for HashMap<String, TaskImportCoverage> {
    fn has_inventory(&self, task: &TaskSummaryRecord) -> bool {
        self.contains_key(&task.task_id)
    }
    fn signature_index_revision(&self, task: &TaskSummaryRecord) -> Option<&str> {
        self.get(&task.task_id)?.signature_index_revision.as_deref()
    }

    fn check(&self, task: &TaskSummaryRecord, imports: &BTreeSet<&str>) -> ImportReadiness {
        let Some(coverage) = self.get(&task.task_id) else {
            return BaseImportsOnly.check(task, imports);
        };
        let extensions: Vec<_> = imports
            .iter()
            .copied()
            .filter(|m| extension_module(m))
            .collect();
        ImportReadiness {
            environment_ready: coverage.local_compiler
                || coverage
                    .worker_modules
                    .iter()
                    .any(|worker| imports.iter().all(|m| worker.contains(*m))),
            signature_index_ready: extensions.iter().all(|m| {
                coverage.indexed_modules.contains(*m)
                    || (*m == "ResearchSupport.GRH"
                        && coverage
                            .indexed_modules
                            .iter()
                            .any(|name| name.starts_with("ResearchSupport.GRHSource.")))
            }),
        }
    }
}

pub(crate) struct BaseImportsOnly;
impl ImportEvidence for BaseImportsOnly {
    fn has_inventory(&self, _: &TaskSummaryRecord) -> bool {
        false
    }
    fn check(&self, _: &TaskSummaryRecord, imports: &BTreeSet<&str>) -> ImportReadiness {
        let base_only = imports.iter().all(|name| base_import(name));
        ImportReadiness {
            environment_ready: base_only,
            signature_index_ready: base_only,
        }
    }
}
