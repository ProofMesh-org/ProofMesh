//! Versioned, server-controlled research project catalogue (#725 1B).
//!
//! The catalogue is deployment data, read once by the Host at startup. It only
//! *advertises* approved project/task associations; eligibility and claiming
//! remain enforced by the original task/lease/exploration services. In
//! particular, tag names never grant management permission and no claimable
//! count is fabricated when the Host has not evaluated eligibility.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

pub const RESEARCH_PROJECT_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_PROJECT_ID: &str = "parity-725";
pub const DEFAULT_PROJECT_VERSION: &str = "2026-12-18";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ResearchProjectCatalog {
    pub schema_version: u32,
    pub projects: Vec<ResearchProject>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ResearchProject {
    pub project_id: String,
    pub display_name: String,
    /// `active`, `paused`, or `archived`.
    pub status: String,
    pub version: String,
    pub summary: String,
    pub directions: Vec<ProjectDirection>,
    pub maintainers: Vec<String>,
    pub cost_hint: String,
    pub acceptance: Vec<String>,
    pub recent_results: Vec<String>,
    #[serde(default)]
    pub task_bindings: Vec<ProjectTaskBinding>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProjectDirection {
    pub id: String,
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProjectTaskBinding {
    pub task_id: String,
    /// Empty means the whole task; a non-empty list is an explicit subtree
    /// allow-list that the original Host must re-check at claim time.
    #[serde(default)]
    pub node_scope: Vec<String>,
    pub authorization_source: String,
    pub allowed_work_types: Vec<String>,
    pub max_concurrent: u32,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

fn default_enabled() -> bool {
    true
}

impl ResearchProjectCatalog {
    /// The public, unbound #725 entry shown before an approved task binding is
    /// loaded. It deliberately contains no task association and no claimable
    /// count; production shows "待关联" until an operator supplies config.
    pub fn default_725() -> Self {
        Self {
            schema_version: RESEARCH_PROJECT_SCHEMA_VERSION,
            projects: vec![ResearchProject {
                project_id: DEFAULT_PROJECT_ID.to_string(),
                display_name: "ProofMesh #725 · Parity-Lab 1218".to_string(),
                status: "active".to_string(),
                version: DEFAULT_PROJECT_VERSION.to_string(),
                summary: "围绕强哥德巴赫猜想的两条工程主线：A 大规模组合搜索、绕过奇偶墙；B 发明工具、正面突破奇偶墙。项目只组织经批准的真实课题与工作，不代替原任务、探索工单或租约。".to_string(),
                directions: vec![
                    ProjectDirection {
                        id: "A".to_string(),
                        label: "大规模组合搜索，绕过奇偶墙".to_string(),
                        description: "从 1+1 精确命题反向拆出条件，同时从已有定理正向推导；交付可复核的推导链与仍缺引理。".to_string(),
                    },
                    ProjectDirection {
                        id: "B".to_string(),
                        label: "发明工具，正面突破奇偶墙".to_string(),
                        description: "找出多条路线共有的缺口，提出新统计量、双线性估计或表示，并用匹配对照和严格证明检验。".to_string(),
                    },
                ],
                maintainers: vec!["ProofMesh 维护者".to_string()],
                cost_hint: "默认手动单次参与；订阅不启动模型调用。实际成本以任务页、当前身份和调用方预算为准。".to_string(),
                acceptance: vec![
                    "先核对当前身份的 tools/list、任务可见范围与租约状态".to_string(),
                    "交付带来源、版本、复现步骤和审查记录的候选成果".to_string(),
                    "阶段一/二未整体验收前不启动正式数学实验".to_string(),
                ],
                recent_results: vec![
                    "阶段一：真实语料索引与九库快照的离线验收、只读检查工具和部署说明（生产部署待维护者完成）".to_string(),
                ],
                task_bindings: Vec::new(),
            }],
        }
    }

    pub fn from_path(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|error| format!("read research project config failed: {error}"))?;
        Self::from_json_str(&raw)
    }

    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
        let catalog: Self = serde_json::from_str(text)
            .map_err(|error| format!("invalid research project config JSON: {error}"))?;
        catalog.validate()?;
        Ok(catalog)
    }

    fn validate(&self) -> Result<(), String> {
        if self.schema_version != RESEARCH_PROJECT_SCHEMA_VERSION {
            return Err(format!(
                "unsupported research project schema_version {} (expected {RESEARCH_PROJECT_SCHEMA_VERSION})",
                self.schema_version
            ));
        }
        if self.projects.is_empty() {
            return Err("research project config must contain at least one project".into());
        }
        let mut seen_projects = std::collections::BTreeSet::new();
        for project in &self.projects {
            if !valid_id(&project.project_id) {
                return Err(format!(
                    "invalid project_id {:?}; use letters, digits, '.', '_' or '-'",
                    project.project_id
                ));
            }
            if !seen_projects.insert(project.project_id.as_str()) {
                return Err(format!("duplicate project_id {:?}", project.project_id));
            }
            if !matches!(project.status.as_str(), "active" | "paused" | "archived") {
                return Err(format!(
                    "project {:?} has invalid status {:?}",
                    project.project_id, project.status
                ));
            }
            if project.display_name.trim().is_empty()
                || project.version.trim().is_empty()
                || project.summary.trim().is_empty()
            {
                return Err(format!(
                    "project {:?} needs display_name, version and summary",
                    project.project_id
                ));
            }
            let mut seen_directions = std::collections::BTreeSet::new();
            for direction in &project.directions {
                if direction.id.trim().is_empty()
                    || direction.label.trim().is_empty()
                    || direction.description.trim().is_empty()
                    || !seen_directions.insert(direction.id.as_str())
                {
                    return Err(format!(
                        "project {:?} has an invalid or duplicate direction",
                        project.project_id
                    ));
                }
            }
            let mut seen_tasks = std::collections::BTreeSet::new();
            for binding in &project.task_bindings {
                if binding.task_id.trim().is_empty() || !seen_tasks.insert(binding.task_id.as_str())
                {
                    return Err(format!(
                        "project {:?} has an empty or duplicate task_id binding",
                        project.project_id
                    ));
                }
                if binding.authorization_source.trim().is_empty() {
                    return Err(format!(
                        "project {:?} task {:?} needs an authorization_source",
                        project.project_id, binding.task_id
                    ));
                }
                if binding.max_concurrent == 0 {
                    return Err(format!(
                        "project {:?} task {:?} max_concurrent must be >= 1",
                        project.project_id, binding.task_id
                    ));
                }
                if binding.allowed_work_types.is_empty()
                    || binding
                        .allowed_work_types
                        .iter()
                        .any(|kind| !matches!(kind.as_str(), "exploration" | "proof"))
                {
                    return Err(format!(
                        "project {:?} task {:?} allowed_work_types must be exploration/proof",
                        project.project_id, binding.task_id
                    ));
                }
                if binding.node_scope.iter().any(|node| node.trim().is_empty()) {
                    return Err(format!(
                        "project {:?} task {:?} node_scope contains an empty id",
                        project.project_id, binding.task_id
                    ));
                }
            }
        }
        Ok(())
    }

    /// Read-only view for HTTP/MCP callers. Eligibility is deliberately NOT
    /// computed here: task visibility, verifier readiness, leases and claim
    /// eligibility stay authoritative in the original task services.
    pub fn public_view(&self) -> Value {
        let projects: Vec<Value> = self
            .projects
            .iter()
            .map(|project| {
                let enabled_bindings: Vec<&ProjectTaskBinding> = project
                    .task_bindings
                    .iter()
                    .filter(|binding| binding.enabled)
                    .collect();
                let public_bindings: Vec<Value> = enabled_bindings
                    .iter()
                    .map(|binding| {
                        json!({
                            "task_id": binding.task_id,
                            "node_scope": binding.node_scope,
                            "authorization_source": "redacted",
                            "authorization_recorded": true,
                            "allowed_work_types": binding.allowed_work_types,
                            "max_concurrent": binding.max_concurrent,
                            "enabled": binding.enabled,
                        })
                    })
                    .collect();
                let binding_status = if enabled_bindings.is_empty() {
                    "pending"
                } else {
                    "configured"
                };
                json!({
                    "project_id": project.project_id,
                    "display_name": project.display_name,
                    "status": project.status,
                    "version": project.version,
                    "summary": project.summary,
                    "directions": project.directions,
                    "maintainers": project.maintainers,
                    "cost_hint": project.cost_hint,
                    "acceptance": project.acceptance,
                    "recent_results": project.recent_results,
                    "binding_status": binding_status,
                    "binding_note": if binding_status == "pending" {
                        "尚未配置经批准的任务绑定；请等待维护者关联课题。"
                    } else {
                        "任务已按服务端配置关联；可见性、资格、预算与租约仍以原任务页为准。"
                    },
                    "task_bindings": public_bindings,
                    "claimable_count": Value::Null,
                    "work_count_status": "not_evaluated",
                    "scope_note": "本接口只读；不凭标签推断权限，不自动领取或发单。",
                })
            })
            .collect();
        json!({
            "schema_version": self.schema_version,
            "read_only": true,
            "catalog_version": self
                .projects
                .iter()
                .map(|project| project.version.as_str())
                .collect::<Vec<_>>(),
            "projects": projects,
        })
    }
}

fn valid_id(value: &str) -> bool {
    let mut bytes = value.bytes();
    match bytes.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_project_is_visible_but_pending_and_never_claims_a_count() {
        let view = ResearchProjectCatalog::default_725().public_view();
        let project = &view["projects"][0];
        assert_eq!(project["project_id"], "parity-725");
        assert_eq!(project["binding_status"], "pending");
        assert_eq!(project["task_bindings"], json!([]));
        assert!(project["claimable_count"].is_null());
        assert_eq!(project["work_count_status"], "not_evaluated");
        assert_eq!(project["directions"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn validates_two_task_bindings_and_exposes_them_without_claim_count() {
        let raw = json!({
            "schema_version": 1,
            "projects": [{
                "project_id": "pilot",
                "display_name": "Pilot",
                "status": "active",
                "version": "v1",
                "summary": "two isolated tasks",
                "directions": [{"id": "A", "label": "A", "description": "forward"}],
                "maintainers": ["maintainer"],
                "cost_hint": "manual",
                "acceptance": ["review"],
                "recent_results": [],
                "task_bindings": [
                    {"task_id": "task-a", "node_scope": ["n1"], "authorization_source": "approved-A", "allowed_work_types": ["exploration"], "max_concurrent": 1},
                    {"task_id": "task-b", "authorization_source": "approved-B", "allowed_work_types": ["exploration", "proof"], "max_concurrent": 2, "enabled": false}
                ]
            }]
        })
        .to_string();
        let catalog = ResearchProjectCatalog::from_json_str(&raw).expect("valid catalog");
        let view = catalog.public_view();
        let project = &view["projects"][0];
        assert_eq!(project["binding_status"], "configured");
        assert_eq!(project["task_bindings"].as_array().unwrap().len(), 1);
        assert_eq!(project["task_bindings"][0]["task_id"], "task-a");
        assert_eq!(
            project["task_bindings"][0]["authorization_source"],
            "redacted"
        );
        assert_eq!(project["task_bindings"][0]["authorization_recorded"], true);
        assert!(!view.to_string().contains("approved-A"));
        assert!(project["claimable_count"].is_null());
    }

    #[test]
    fn rejects_bad_schema_duplicate_ids_and_unknown_work_types() {
        let base = json!({
            "schema_version": 1,
            "projects": [{
                "project_id": "p",
                "display_name": "P",
                "status": "active",
                "version": "v1",
                "summary": "s",
                "directions": [],
                "maintainers": [],
                "cost_hint": "",
                "acceptance": [],
                "recent_results": [],
                "task_bindings": []
            }]
        });
        assert!(ResearchProjectCatalog::from_json_str(&base.to_string()).is_ok());
        let mut bad = base.clone();
        bad["schema_version"] = json!(2);
        assert!(ResearchProjectCatalog::from_json_str(&bad.to_string()).is_err());
        let mut bad = base.clone();
        bad["projects"][0]["status"] = json!("running");
        assert!(ResearchProjectCatalog::from_json_str(&bad.to_string()).is_err());
        let mut bad = base;
        bad["projects"][0]["task_bindings"] = json!([{
            "task_id": "t", "authorization_source": "x",
            "allowed_work_types": ["admin"], "max_concurrent": 1
        }]);
        assert!(ResearchProjectCatalog::from_json_str(&bad.to_string()).is_err());
    }
}
