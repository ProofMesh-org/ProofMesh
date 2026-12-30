use super::*;
use crate::mcp::PlannerToolsBackend;
use async_trait::async_trait;

pub(super) struct PlannerToolsBridge {
    pub(super) repo: InMemoryPlannerRepo,
}

#[async_trait]
impl PlannerToolsBackend for PlannerToolsBridge {
    async fn call(
        &self,
        session: &McpSession,
        tool: &str,
        args: &Value,
        _now: f64,
    ) -> Result<Value, DomainError> {
        let actor = PlannerActor {
            role: session
                .auth
                .primary_role
                .clone()
                .unwrap_or_else(|| "prover".into()),
            member_id: session.auth.member_id.clone(),
        };
        match tool {
            "create_task" => {
                let input = CreateTaskInput {
                    task_id: args
                        .get("task_id")
                        .and_then(Value::as_str)
                        .unwrap_or("task_test_1")
                        .into(),
                    root_node_id: args
                        .get("root_node_id")
                        .and_then(Value::as_str)
                        .unwrap_or("root_test_1")
                        .into(),
                    module_name: args["module_name"].as_str().unwrap_or("Demo.Task").into(),
                    frozen_statement: args["frozen_statement"]
                        .as_str()
                        .unwrap_or("theorem goal : True")
                        .into(),
                    imports: Vec::new(),
                    backend: "lean".into(),
                    allowed_imports: None,
                    shared_prelude: String::new(),
                    owner_planner: None,
                    co_planners: Vec::new(),
                    priority: 10,
                    tags: Vec::new(),
                    dispatch_enabled: true,
                };
                Ok(json!(
                    PlannerWriteService::new(self.repo.clone())
                        .with_planner_can_create_tasks(session.planner_can_create_tasks)
                        .create_task(&actor, input)
                        .await?
                ))
            }
            "update_task_policy" => Ok(json!({
                "task_id": args["task_id"].as_str().unwrap_or("task_1"),
                "ok": true,
            })),
            other => Err(DomainError::ServiceUnavailable(format!(
                "unsupported test tool {other}"
            ))),
        }
    }
}
