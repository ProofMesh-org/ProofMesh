//! Unit tests for `WorkbenchService::get_task_overview` (`C-019` pending_proposals + server_time).

use super::*;
use async_trait::async_trait;
use pm_domain::{ReplanProposalDetail, TaskRecord};

struct OverviewStubRepo {
    task: TaskRecord,
    proposals: Vec<ReplanProposalDetail>,
}

#[async_trait]
impl TaskRepository for OverviewStubRepo {
    async fn task_summaries(
        &self,
        _: f64,
        _: &TaskListFilter,
    ) -> Result<Vec<TaskSummaryRecord>, DataError> {
        Ok(Vec::new())
    }
    async fn task_catalogue(
        &self,
        _: f64,
        _: &TaskListFilter,
    ) -> Result<
        (
            Vec<TaskSummaryRecord>,
            BTreeMap<String, Vec<NodeSummaryRecord>>,
            BTreeMap<String, Vec<TaskFailureClassRecord>>,
        ),
        DataError,
    > {
        Ok((Vec::new(), BTreeMap::new(), BTreeMap::new()))
    }
    async fn node_detail(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Option<pm_domain::NodeDetailRecord>, DataError> {
        Ok(None)
    }
    async fn get_task(&self, task_id: &str) -> Result<Option<TaskRecord>, DataError> {
        Ok((self.task.task_id == task_id).then(|| self.task.clone()))
    }
    async fn task_failure_history(
        &self,
        _: &str,
        _: f64,
    ) -> Result<Vec<TaskFailureClassRecord>, DataError> {
        Ok(Vec::new())
    }
    async fn list_task_nodes(&self, _: &str, _: f64) -> Result<Vec<NodeSummaryRecord>, DataError> {
        Ok(vec![
            NodeSummaryRecord {
                node_id: "n-1".into(),
                status: "LEASED".into(),
                claimed_by: Some("Ada:1".into()),
                version: 1,
                lease_epoch: 7,
                lease_expires_at: Some(1400.0),
                ..Default::default()
            },
            // Effective OPEN rows may still carry a previous lease in storage.
            NodeSummaryRecord {
                node_id: "n-2".into(),
                status: "OPEN".into(),
                claimed_by: Some("Bob:1".into()),
                lease_epoch: 8,
                lease_expires_at: Some(1100.0),
                ..Default::default()
            },
        ])
    }
    async fn list_task_notes(
        &self,
        _: &str,
        _: i64,
        _: Option<i64>,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<(Vec<TaskNote>, i64), DataError> {
        Ok((Vec::new(), 0))
    }
    async fn note_node_task(&self, _: &str) -> Result<Option<String>, DataError> {
        Ok(None)
    }
    async fn list_pending_replan_proposals(
        &self,
        task_id: &str,
    ) -> Result<Vec<ReplanProposalDetail>, DataError> {
        if task_id == self.task.task_id {
            Ok(self.proposals.clone())
        } else {
            Ok(Vec::new())
        }
    }
}

fn sample_service() -> WorkbenchService<OverviewStubRepo> {
    let repo = OverviewStubRepo {
        task: TaskRecord {
            task_id: "T-19".into(),
            module_name: "Demo.Mod".into(),
            status: "ACTIVE".into(),
            backend: "lean".into(),
            merged_source: Some("-- merged".into()),
            dispatch_enabled: true,
            ..Default::default()
        },
        proposals: vec![ReplanProposalDetail {
            proposal_id: "rp-1".into(),
            task_id: "T-19".into(),
            target_node_id: "n-1".into(),
            proposer_member: "Ada".into(),
            proposer_model_id: "m1".into(),
            proposer_model_family: "fam".into(),
            proposer_harness: "cli".into(),
            proposer_tier: "S".into(),
            status: "PENDING".into(),
            keep_children: vec![],
            shared_child_ids: vec![],
            child_specs: vec![],
            glue_proof: "trivial".into(),
            glue_helpers: String::new(),
            rationale: "better split".into(),
            target_version: 1,
            reviewed_by: None,
            review_note: String::new(),
            created_at: 10.0,
            reviewed_at: None,
        }],
    };
    WorkbenchService::new(repo, TierConfig::default())
}

#[tokio::test]
async fn task_overview_includes_server_time_and_pending_proposals_for_prover_and_planner() {
    let svc = sample_service();

    let prover = AuthContext {
        member_id: Some("Ada".into()),
        roles: BTreeSet::from(["prover".into()]),
        primary_role: Some("prover".into()),
        ..Default::default()
    };
    let prover_view = svc
        .get_task_overview(&prover, 1234.5, "T-19")
        .await
        .unwrap();
    assert_eq!(prover_view["server_time"], json!(1234.5));
    assert_eq!(prover_view["pending_proposals"][0]["proposal_id"], "rp-1");
    assert!(prover_view.get("merged_source").is_none());

    let planner = AuthContext {
        member_id: Some("PlanA".into()),
        roles: BTreeSet::from(["planner".into()]),
        primary_role: Some("planner".into()),
        ..Default::default()
    };
    let planner_view = svc
        .get_task_overview(&planner, 1235.5, "T-19")
        .await
        .unwrap();
    assert_eq!(planner_view["server_time"], json!(1235.5));
    assert_eq!(planner_view["nodes"][0]["claimed_by"], "Ada:1");
    assert_eq!(planner_view["nodes"][0]["version"], 1);
    assert_eq!(planner_view["nodes"][0]["lease_epoch"], 7);
    assert!(planner_view["nodes"][1]["claimed_by"].is_null());
    assert!(planner_view["nodes"][1]["lease_epoch"].is_null());
    assert_eq!(planner_view["pending_proposals"][0]["proposal_id"], "rp-1");
    assert_eq!(planner_view["merged_source"], "-- merged");
}

#[tokio::test]
async fn editor_index_keeps_versions_and_live_leases_without_node_bodies() {
    let service = sample_service();
    let auth = AuthContext {
        member_id: Some("Ada".into()),
        agent_id: Some("Ada:1".into()),
        roles: BTreeSet::from(["prover".into()]),
        primary_role: Some("prover".into()),
        ..Default::default()
    };
    let query = pm_domain::TaskTreeQuery::overview(&[("view".into(), "editor".into())]).unwrap();
    let view = service
        .task_tree(&auth, 1234.5, "T-19", &query)
        .await
        .unwrap();
    assert_eq!(view["nodes"][0]["draft_lease_matches"], true);
    assert_eq!(view["nodes"][0]["lease_epoch"], 7);
    assert_eq!(view["nodes"][0]["version"], 1);
    assert_eq!(view["pending_proposals"][0]["proposal_id"], "rp-1");
    assert!(view["nodes"][1].get("claimed_by").is_none());
    assert!(view["nodes"][1].get("lease_epoch").is_none());
    assert!(view["nodes"][0].get("statement").is_none());
    assert!(view["nodes"][0].get("imports").is_none());
    assert!(matches!(
        service.task_tree(&auth, 1234.5, "missing", &query).await,
        Err(DomainError::NotFound(_))
    ));
}

#[tokio::test]
async fn task_overview_summary_keeps_pending_proposals_for_allowed_roles() {
    let svc = sample_service();
    for (role, roles) in [
        ("prover", BTreeSet::from(["prover".into()])),
        ("planner", BTreeSet::from(["planner".into()])),
        ("admin", BTreeSet::from(["admin".into()])),
    ] {
        let auth = AuthContext {
            member_id: Some(role.into()),
            roles,
            primary_role: Some(role.into()),
            ..Default::default()
        };
        let view = svc
            .get_task_overview_with_options(&auth, 1234.5, "T-19", false)
            .await
            .unwrap();
        assert_eq!(view["pending_proposals"][0]["proposal_id"], "rp-1");
        assert!(view.get("merged_source").is_none());
        assert!(view.get("merged_manifest").is_none());
    }
}
