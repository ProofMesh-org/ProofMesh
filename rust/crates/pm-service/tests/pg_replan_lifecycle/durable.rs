use super::*;
use pm_data::{ExternalVerifierRepository, NodeWriteRepository};
use std::time::Duration;

#[path = "approval_prune.rs"]
mod approval_prune;

#[path = "capacity.rs"]
mod capacity;

#[path = "operation.rs"]
mod operation;

fn session(role: &str, name: &str) -> McpSession {
    McpSession::from_auth(AuthContext {
        member_id: Some(name.into()),
        primary_role: Some(role.into()),
        roles: BTreeSet::from([role.to_string()]),
        ..Default::default()
    })
}

fn host(
    pool: &PgPoolHandle,
    api: &Arc<MockTrustedApi>,
) -> (
    McpService<PgRepositories>,
    Arc<ExternalVerifierBridge<PgRepositories>>,
) {
    host_with_config(pool, api, McpConfig::default())
}

fn host_with_config(
    pool: &PgPoolHandle,
    api: &Arc<MockTrustedApi>,
    config: McpConfig,
) -> (
    McpService<PgRepositories>,
    Arc<ExternalVerifierBridge<PgRepositories>>,
) {
    let repo = PgRepositories::new(pool.clone());
    let bridge = Arc::new(
        ExternalVerifierBridge::new(repo.clone(), api.clone())
            .with_glue_inline_wait(Duration::ZERO),
    );
    let tools =
        RepositoryPlannerTools::new(repo.clone(), "lean").with_external_verifier(bridge.clone());
    let config = config
        .with_external_verifier(bridge.clone())
        .with_planner_tools(Arc::new(tools));
    (McpService::new(repo, config), bridge)
}

async fn seed(pool: &PgPoolHandle) -> Arc<MockTrustedApi> {
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, owner_planner)
         VALUES ('t', 'Demo.Replan', 'theorem root_goal : True', '[\"Mathlib\"]', 'lean', 'Planner');
         INSERT INTO nodes(task_id, node_id, parent_node_id, status, statement, imports) VALUES
         ('t', 'root', NULL, 'DECOMPOSED', 'theorem root_goal : True', '[\"Mathlib\"]'),
         ('t', 'kept', 'root', 'VERIFIED', 'True', '[\"Mathlib\"]'),
         ('t', 'branch', 'root', 'LEASED', 'True', '[\"Mathlib\"]');
         UPDATE nodes SET lease_epoch=4, claimed_by='Other:1', lease_expires_at=500,
             initial_activity_deadline_at=400, max_verify_attempts=2, verify_attempts_used=2
             WHERE node_id='branch';"
    ).execute(pool.pool()).await.unwrap();
    let api = Arc::new(MockTrustedApi::passing());
    api.set_status(TrustedJobStatus::Pending {
        state: "queued".into(),
    });
    api
}

fn pass(api: &MockTrustedApi) {
    api.set_status(TrustedJobStatus::Completed {
        outcome: "passed".into(),
        trusted: true,
        failure_class: None,
        verified: true,
        receipt_json: json!({"verified": true}),
    });
}

// Keep the durable:: prefix on all of these tests.
include!("durable_proposals.rs");
include!("durable_jobs.rs");
