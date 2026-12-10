//! Read-only catalogue projections over the task repository.
use crate::auth::{AuthContext, ReadRoute};
use pm_data::{DataError, TaskRepository};
use pm_domain::{
    DomainError, NodeSummaryRecord, TaskCatalogueEntry, TaskListFilter, TaskSolvability,
    TaskSummaryRecord,
};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

const PAUSED_TAG: &str = "goldbach:catalogue-paused";

pub use pm_domain::TaskQuery;

fn tags(raw: &[String]) -> (Vec<&str>, bool) {
    (
        raw.iter()
            .map(String::as_str)
            .filter(|s| *s != PAUSED_TAG)
            .collect(),
        raw.iter().any(|s| s == PAUSED_TAG),
    )
}

fn base_import(name: &str) -> bool {
    matches!(
        name.split('.').next(),
        Some("Mathlib" | "Init" | "Lean" | "Std" | "Lake")
    ) || matches!(name, "Main" | "Statements")
        || name.starts_with("Lib.")
        || name.starts_with("New.")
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
}

/// A snapshot resolved by the host for one task's pinned versions and overlays.
/// `local_compiler` selects the local compiler. Each remote entry describes one eligible
/// worker; their inventories must never be unioned to satisfy a single import set.
#[derive(Default)]
pub struct TaskImportCoverage {
    pub local_compiler: bool,
    pub worker_modules: Vec<BTreeSet<String>>,
    pub indexed_modules: BTreeSet<String>,
}

impl ImportEvidence for HashMap<String, TaskImportCoverage> {
    fn check(&self, task: &TaskSummaryRecord, imports: &BTreeSet<&str>) -> ImportReadiness {
        let Some(coverage) = self.get(&task.task_id) else {
            return BaseImportsOnly.check(task, imports);
        };
        let extensions: Vec<_> = imports
            .iter()
            .copied()
            .filter(|m| !base_import(m))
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
    fn check(&self, _: &TaskSummaryRecord, imports: &BTreeSet<&str>) -> ImportReadiness {
        let base_only = imports.iter().all(|name| base_import(name));
        ImportReadiness {
            environment_ready: base_only,
            signature_index_ready: base_only,
        }
    }
}

fn solvability(
    task: &TaskSummaryRecord,
    nodes: &[NodeSummaryRecord],
    evidence: &dyn ImportEvidence,
) -> TaskSolvability {
    let completed = task.open_nodes == 0
        && matches!(
            task.status.as_str(),
            "MERGED" | "PREFLIGHT_PASSED" | "GOLDBACH_PROVED"
        );
    let by_id: HashMap<_, _> = nodes.iter().map(|n| (&n.node_id, n)).collect();
    let parents: HashSet<_> = nodes
        .iter()
        .filter(|n| n.status != "PRUNED")
        .filter_map(|n| n.parent_node_id.as_ref())
        .collect();
    let mut ready_nodes = 0;
    let mut any_imports = false;
    let mut any_index = false;
    let mut any_deps = false;
    if task.open_nodes > 0 {
        for node in nodes
            .iter()
            .filter(|n| n.status == "OPEN" && !n.dispatch_paused && !parents.contains(&n.node_id))
        {
            let deps_ready = node.depends_on.iter().all(|id| {
                by_id
                    .get(id)
                    .is_some_and(|dep| matches!(dep.status.as_str(), "VERIFIED" | "DECOMPOSED"))
            });
            let imports = node
                .imports
                .iter()
                .chain(
                    node.depends_on
                        .iter()
                        .filter_map(|id| by_id.get(id))
                        .flat_map(|dep| &dep.imports),
                )
                .map(String::as_str)
                .collect();
            let coverage = evidence.check(task, &imports);
            any_imports |= coverage.environment_ready;
            any_index |= coverage.signature_index_ready;
            any_deps |= deps_ready;
            ready_nodes += i64::from(
                deps_ready && coverage.environment_ready && coverage.signature_index_ready,
            );
        }
    }
    let ready = completed || ready_nodes > 0;
    let mut tags = vec![if ready { "solvable" } else { "not_solvable" }];
    if !completed {
        tags.extend([
            if any_imports {
                "imports_ready"
            } else {
                "imports_unavailable"
            },
            if any_index {
                "signature_index_ready"
            } else {
                "signature_index_unavailable"
            },
            if any_deps {
                "dependencies_ready"
            } else {
                "dependencies_waiting"
            },
        ]);
    }
    TaskSolvability {
        ready,
        open_nodes: task.open_nodes,
        ready_open_nodes: ready_nodes,
        dependencies_ready: any_deps,
        environment_ready: any_imports,
        signature_index_ready: any_index,
        tags: tags.into_iter().map(str::to_owned).collect(),
    }
}

pub(crate) async fn summary<R: TaskRepository>(
    repo: &R,
    mut task: TaskSummaryRecord,
    now: f64,
    evidence: &dyn ImportEvidence,
) -> Result<TaskCatalogueEntry, DomainError> {
    let nodes = if task.open_nodes > 0 {
        repo.list_task_nodes(&task.task_id, now)
            .await
            .map_err(DataError::into_domain)?
    } else {
        vec![]
    };
    let solvability = solvability(&task, &nodes, evidence);
    let catalogue_paused = task.tags.iter().any(|tag| tag == PAUSED_TAG);
    task.tags.retain(|tag| tag != PAUSED_TAG);
    Ok(TaskCatalogueEntry {
        task,
        catalogue_paused,
        solvability_tags: solvability.tags.clone(),
        solvability,
    })
}

pub struct WorkbenchService<R> {
    pub(crate) evidence: Arc<dyn ImportEvidence>,
    repo: R,
}
impl<R: TaskRepository> WorkbenchService<R> {
    pub fn new(repo: R) -> Self {
        Self {
            repo,
            evidence: Arc::new(BaseImportsOnly),
        }
    }
    pub async fn list_tasks(
        &self,
        auth: &AuthContext,
        now: f64,
        query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError> {
        auth.authorize(ReadRoute::Tasks)?;
        if query.managed_only && !auth.planner() {
            return Err(DomainError::Forbidden("planner role required".into()));
        }
        let filter = TaskListFilter {
            managed_member: if query.managed_only && !auth.roles.contains("admin") {
                auth.member_id.clone()
            } else {
                None
            },
        };
        let mut tasks = vec![];
        for t in self
            .repo
            .task_summaries(now, &filter)
            .await
            .map_err(DataError::into_domain)?
        {
            let entry = summary(&self.repo, t, now, self.evidence.as_ref()).await?;
            if !query.ready_only || entry.solvability.ready_open_nodes > 0 {
                tasks.push(json!(entry));
            }
        }
        Ok(tasks)
    }

    pub async fn get_task_overview(
        &self,
        auth: &AuthContext,
        now: f64,
        task_id: &str,
    ) -> Result<Value, DomainError> {
        auth.authorize(ReadRoute::Tasks)?;
        let t = self
            .repo
            .get_task(task_id)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::NotFound(task_id.into()))?;
        let nodes = self
            .repo
            .list_task_nodes(task_id, now)
            .await
            .map_err(DataError::into_domain)?;
        let paused_count = nodes
            .iter()
            .filter(|n| {
                n.dispatch_paused && matches!(n.status.as_str(), "OPEN" | "LEASED" | "NEEDS_REPLAN")
            })
            .count();
        let nodes: Vec<_>=nodes.iter().map(|n|{
            let leased=n.status=="LEASED";
            json!({
                "node_id":n.node_id,"parent_node_id":n.parent_node_id,"status":n.status,
                "statement":n.statement,"imports":n.imports,"version":n.version,"depends_on":n.depends_on,
                "dispatch_paused":n.dispatch_paused,"difficulty":n.difficulty,
                "min_tier":n.min_tier,"preferred_tier":n.preferred_tier,
                "claimed_by":n.claimed_by.as_ref().filter(|_|leased),
                "lease_expires_at":n.lease_expires_at.filter(|_|leased),
                "model_id":n.model_id,"model_family":n.model_family,"harness":n.harness,
            })
        }).collect();
        let (tags, paused) = tags(&t.tags);
        let mut view = json!({
            "task_id":t.task_id,"module_name":t.module_name,"status":t.status,"backend":t.backend,
            "owner_planner":t.owner_planner,"co_planners":t.co_planners,"priority":t.priority,"tags":tags,
            "catalogue_paused":paused,"dispatch_enabled":t.dispatch_enabled,"frozen_statement":t.frozen_statement,
            "shared_prelude":t.shared_prelude,"imports":t.imports,"nodes":nodes,"paused_count":paused_count,
        });
        if auth.planner() {
            view["merged_source"] = json!(t.merged_source);
            view["merge_error"] = json!(t.merge_error);
        }
        Ok(view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_requires_both_worker_coverage_and_signatures() {
        struct Evidence(ImportReadiness);
        impl ImportEvidence for Evidence {
            fn check(&self, task: &TaskSummaryRecord, imports: &BTreeSet<&str>) -> ImportReadiness {
                assert_eq!(task.task_id, "example");
                assert_eq!(*imports, BTreeSet::from(["Custom.A", "Custom.B"]));
                self.0
            }
        }
        let task = TaskSummaryRecord {
            task_id: "example".into(),
            open_nodes: 1,
            ..Default::default()
        };
        let nodes = [
            NodeSummaryRecord {
                node_id: "leaf".into(),
                status: "OPEN".into(),
                imports: vec!["Custom.A".into()],
                depends_on: vec!["dep".into()],
                ..Default::default()
            },
            NodeSummaryRecord {
                node_id: "dep".into(),
                status: "VERIFIED".into(),
                imports: vec!["Custom.B".into()],
                ..Default::default()
            },
        ];
        for mounted in [false, true] {
            for indexed in [false, true] {
                let summary = solvability(
                    &task,
                    &nodes,
                    &Evidence(ImportReadiness {
                        environment_ready: mounted,
                        signature_index_ready: indexed,
                    }),
                );
                assert_eq!(summary.ready, mounted && indexed);
                assert_eq!(summary.environment_ready, mounted);
                assert_eq!(summary.signature_index_ready, indexed);
            }
        }
    }
}
