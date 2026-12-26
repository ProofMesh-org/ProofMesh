//! Native task tools against PostgreSQL. Cover the error contract for corrupt
//! task JSON (#807) and validation before creating a task and its root (#785).

use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_service::auth::{AuthContext, StaticTokenConfig};
use pm_service::live::{tiers::TierConfig, LiveService};
use pm_service::mcp::planner_tools::RepositoryPlannerTools;
use pm_service::mcp::{McpConfig, McpOutcome, McpService, McpSession};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;

#[path = "pg_mcp_list_tasks/dispatch_claim.rs"]
mod dispatch_claim;

struct Cleanup {
    admin: PgPoolHandle,
    schema: String,
}

impl Cleanup {
    async fn finish(self) {
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(self.admin.pool())
            .await
            .unwrap();
        self.admin.close().await;
    }
}

async fn fixture() -> Option<(PgPoolHandle, Cleanup)> {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
        );
        return None;
    };
    let mut nonce = [0u8; 8];
    getrandom::getrandom(&mut nonce).unwrap();
    let schema = format!("pm_mcp_list_{}", hex::encode(nonce));
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        1_700_000_000.,
    )
    .await
    .unwrap();
    Some((pool, Cleanup { admin, schema }))
}

#[tokio::test]
async fn corrupt_task_json_from_postgres_reaches_native_list_tasks_as_internal_error() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,co_planners,tags,merged_source) \
         VALUES ('t-bad','Demo','True','[\"Mathlib\"]','lean','owner','[]','{not-json','')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool);
    let planner_tools = Arc::new(RepositoryPlannerTools::new(repo.clone(), "lean"));
    let config = McpConfig::default().with_planner_tools(planner_tools);
    let service = McpService::new(repo, config);
    let auth = AuthContext {
        primary_role: Some("planner".into()),
        roles: BTreeSet::from(["planner".to_string()]),
        ..Default::default()
    };
    let session = McpSession::from_auth(auth);
    let outcome = service
        .dispatch(
            &session,
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_work","arguments":{"view":"tasks"}}}),
            1_700_000_000.0,
        )
        .await;
    let McpOutcome::Reply(response) = outcome else {
        panic!("expected reply, got {outcome:?}");
    };
    assert_eq!(response["result"]["isError"], true, "{response}");
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert_eq!(text, "internal_error", "{response}");
    let full = response.to_string();
    assert!(!full.contains("invalid input syntax"), "{full}");
    assert!(!full.contains("22P02"), "{full}");
    assert!(!full.contains("jsonb"), "{full}");
    assert!(!full.contains("invalid input"), "{full}");
    cleanup.finish().await;
}

#[tokio::test]
async fn native_create_rejects_unchecked_preludes_and_stores_blanks_as_empty() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let planner = Arc::new(RepositoryPlannerTools::new(repo.clone(), "lean"));
    let service = McpService::new(repo, McpConfig::default().with_planner_tools(planner));
    let session = McpSession::from_auth(AuthContext {
        member_id: Some("planner".into()),
        primary_role: Some("admin".into()),
        roles: BTreeSet::from(["admin".to_string()]),
        ..Default::default()
    });
    let create = async |prelude: &str| {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "manage_task",
                "arguments": {
                    "action": "create",
                    "task_id": "L-share",
                    "root_node_id": "root_share",
                    "module_name": "Demo.Prelude",
                    "frozen_statement": "theorem goal : True",
                    "shared_prelude": prelude
                }
            }
        });
        let outcome = service.dispatch(&session, &request, 1_700_000_000.0).await;
        let McpOutcome::Reply(response) = outcome else {
            panic!("expected MCP reply");
        };
        response
    };
    let invalid = create("def shared : Nat := 1").await;
    assert_eq!(invalid["result"]["isError"], true, "{invalid}");
    assert!(invalid["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("shared_prelude"));
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM tasks WHERE task_id='L-share'),
        (SELECT count(*) FROM nodes WHERE task_id='L-share')",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (0, 0));
    let created = create(" \n\u{b}\u{c} ").await;
    assert_eq!(created["result"]["isError"], false, "{created}");
    let stored: String =
        sqlx::query_scalar("SELECT shared_prelude FROM tasks WHERE task_id='L-share'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(stored, "");
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn member_model_tier_controls_both_claim_paths() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ('tiers','Demo.Tiers','True','[]','lean');
         INSERT INTO nodes(task_id,node_id,status,statement,imports,min_tier) VALUES
         ('tiers','direct','OPEN','True','[]','B'), ('tiers','next','OPEN','True','[]','B')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let model = "DeepSeek/DeepSeek_Flash_1214-high";
    let rule = |tier: &str| vec![("deepseek-flash-1214".into(), tier.to_owned())];
    let tiers = TierConfig {
        tier_overrides: rule("C"),
        member_tier_overrides: [("Ada".into(), rule("B"))].into(),
        ..Default::default()
    };
    let live = LiveService::new(
        (),
        (),
        &StaticTokenConfig {
            public_dashboard: true,
            ..Default::default()
        },
        tiers.clone(),
    );
    let repo = PgRepositories::new(pool.clone());
    let planner = RepositoryPlannerTools::new(repo.clone(), "lean")
        .with_workbench(pm_service::WorkbenchService::new(repo.clone(), tiers));
    let mcp = McpService::new(
        repo,
        McpConfig {
            model_tiers: live.model_tier_catalog(),
            ..Default::default()
        }
        .with_planner_tools(Arc::new(planner)),
    );
    let classify = |auth: &AuthContext| {
        live.model_tiers_for(auth, Some(model)).unwrap()["classification"].take()
    };
    assert_eq!(classify(&AuthContext::default())["tier"], "C");
    for (member, tier) in [("Bob", "C"), ("Ada", "B")] {
        let auth = AuthContext {
            member_id: Some(member.into()),
            primary_role: Some("prover".into()),
            roles: BTreeSet::from(["prover".into()]),
            ..Default::default()
        };
        let expected = classify(&auth);
        assert_eq!(expected["canonical_model"], "deepseek-flash-1214");
        assert_eq!(expected["tier"], tier);
        assert_eq!(expected["matched_by"], "override");
        let session = McpSession::from_auth(auth);
        let call = async |name: &str, mut args: Value| {
            args["model_id"] = json!(model);
            let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":name,"arguments":args}});
            let McpOutcome::Reply(reply) = mcp.dispatch(&session, &request, 1_700_000_000.).await
            else {
                panic!("expected MCP reply");
            };
            let result = &reply["result"];
            let text = result["content"][0]["text"]
                .as_str()
                .expect("tool response");
            if result["isError"] == true {
                return Err(text.to_owned());
            }
            Ok(serde_json::from_str::<Value>(text).unwrap())
        };
        let direct = call(
            "claim_node",
            json!({"node_id":"direct","available_minutes":60,"max_verify_attempts":4}),
        )
        .await;
        let next = call(
            "claim_node",
            json!({"task_id":"tiers","available_minutes":30,"max_verify_attempts":2}),
        )
        .await
        .unwrap();
        if tier == "C" {
            assert!(direct.unwrap_err().contains("minimum tier"));
            assert_eq!(next["dispatched"], false);
        } else {
            let direct = direct.unwrap();
            assert_eq!(direct["node_id"], "direct");
            assert_eq!(direct["session_deadline_at"], 1_700_003_600.0);
            assert_eq!(direct["max_verify_attempts"], 4);
            assert_eq!(direct["verify_attempts_used"], 0);
            assert_eq!(next["session_deadline_at"], 1_700_001_800.0);
            assert_eq!(next["max_verify_attempts"], 2);
            assert_eq!(next["verify_attempts_used"], 0);
            assert_eq!(next["node_id"], "next");
        }
    }
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn dispatch_queue_honours_typed_limits_text_clients_and_task_tags() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    sqlx::query(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,tags) VALUES
        ('t-alpha','Demo.Alpha','True','[]','lean','["alpha","shared"]'),
        ('t-beta','Demo.Beta','True','[]','lean','["beta","shared"]')"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,status,statement,imports) VALUES
        ('t-alpha','a1','OPEN','True','[]'),('t-alpha','a2','OPEN','True','[]'),
        ('t-beta','b1','OPEN','True','[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    sqlx::query(r#"UPDATE nodes SET depends_on='["a1"]' WHERE node_id='a2'"#)
        .execute(pool.pool())
        .await
        .unwrap();

    let repo = PgRepositories::new(pool.clone());
    let tiers = TierConfig::new(
        repo.init_model_tiers(&[], &Default::default())
            .await
            .unwrap(),
    );
    let live = LiveService::new((), (), &Default::default(), tiers.clone());
    let planner = Arc::new(
        RepositoryPlannerTools::new(repo.clone(), "lean")
            .with_workbench(pm_service::WorkbenchService::new(repo.clone(), tiers)),
    );
    let service = McpService::new(
        repo,
        McpConfig {
            model_tiers: live.model_tier_catalog(),
            ..Default::default()
        }
        .with_planner_tools(planner),
    );
    let session = McpSession::from_auth(AuthContext {
        member_id: Some("Plan".into()),
        primary_role: Some("planner".into()),
        roles: BTreeSet::from(["planner".to_string()]),
        ..Default::default()
    });
    let call = async |mut args: serde_json::Value| {
        args["model_id"] = json!("gpt-6.2-astra");
        let mut arguments = args;
        arguments["view"] = json!("dispatch_queue");
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"list_work","arguments":arguments}});
        let McpOutcome::Reply(response) =
            service.dispatch(&session, &request, 1_700_000_000.).await
        else {
            panic!("expected native MCP reply")
        };
        response["result"].clone()
    };
    let parse = |reply: serde_json::Value| {
        assert_eq!(reply["isError"], false, "{reply}");
        serde_json::from_str::<serde_json::Value>(reply["content"][0]["text"].as_str().unwrap())
            .unwrap()
    };
    let full = parse(call(json!({})).await);
    assert_eq!(full["queue"].as_array().unwrap().len(), 3, "{full}");
    let one = parse(call(json!({"limit":1,"ready_only":false})).await);
    assert_eq!(one["queue"].as_array().unwrap().len(), 1);
    let old = parse(call(json!({"limit":"1","ready_only":"false"})).await);
    assert_eq!(one, old);
    let ready = parse(call(json!({"ready_only":true})).await);
    let old_ready = parse(call(json!({"ready_only":"true"})).await);
    assert_eq!(ready, old_ready);
    let eligible = ready["queue"].as_array().unwrap();
    assert_eq!(eligible.len(), 2, "{ready}");
    assert!(eligible.iter().all(|row| row["node_id"] != "a2"));
    let beta = parse(call(json!({"required_tags":["shared","beta"]})).await);
    assert_eq!(beta["active_tasks"].as_array().unwrap().len(), 1);
    assert_eq!(beta["queue"].as_array().unwrap().len(), 1);
    assert_eq!(beta["queue"][0]["node_id"], "b1");
    let empty = parse(call(json!({"required_tags":["alpha","beta"]})).await);
    assert_eq!(empty["queue"], json!([]));
    for args in [
        json!({"required_tags":"alpha"}),
        json!({"required_tags":[" "]}),
        json!({"required_tags":[1]}),
        json!({"limit":0}),
        json!({"limit":1.5}),
        json!({"ready_only":1}),
    ] {
        let response = call(args.clone()).await;
        assert_eq!(response["isError"], true, "{args} => {response}");
    }
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn postgres_notice_replay_delivery_acknowledgement_and_revoke_share_one_record() {
    use pm_data::McpProverRepository;
    use pm_domain::{NoticeFeedQuery, PublishNoticeDbParams};
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let publish = async |now| {
        repo.publish_global_notice(&PublishNoticeDbParams {
            publisher: "Plan".into(),
            request_key: "demo".into(),
            audience: "agent".into(),
            body: "New agenda".into(),
            level: "info".into(),
            public: false,
            action: "inform".into(),
            task_id: None,
            starts_at: None,
            expires_at: None,
            deadline: None,
            now,
        })
        .await
        .unwrap()
    };
    let first = publish(100.).await;
    let again = publish(101.).await;
    assert_eq!(first, again);
    let id = first.id;
    let list = async |who: &str, now| {
        repo.list_agent_notices(
            &NoticeFeedQuery {
                audience: "agent".into(),
                after_id: 0,
                latest: false,
                public_only: false,
                unread_only: true,
                member: Some(who.into()),
                record_delivery: true,
            },
            now,
        )
        .await
        .unwrap()
    };
    let (delivered, _schedule) = list("Ada", 102.).await;
    assert_eq!(delivered[0].id, id);
    repo.acknowledge_global_notice(id, "Ada", 103.)
        .await
        .unwrap();
    assert!(list("Ada", 104.).await.0.is_empty());
    assert_eq!(list("Bo", 104.).await.0[0].id, id);
    repo.revoke_global_notice(id, "Plan", 105.).await.unwrap();
    assert!(list("Bo", 106.).await.0.is_empty());
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM global_notices WHERE request_key='demo' AND revoked_at IS NOT NULL",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(count, 1);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn replan_requires_checked_glue_and_rejects_repeated_reviews() {
    use pm_domain::{DomainError, PlannerActor, RejectReplanProposalInput};
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    sqlx::query("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend) VALUES ('r','Demo.Plan','True','[]','lean')").execute(pool.pool()).await.unwrap();
    sqlx::query("INSERT INTO nodes(task_id,node_id,status,statement,imports) VALUES ('r','n','OPEN','True','[]')").execute(pool.pool()).await.unwrap();

    // Proposals require an external verifier. Retired tools return JSON-RPC errors,
    // while canonical replan requests expose validation failures as tool errors.
    let planner = Arc::new(RepositoryPlannerTools::new(repo.clone(), "lean"));
    let service = McpService::new(
        repo.clone(),
        McpConfig::default().with_planner_tools(planner),
    );
    let admin = McpSession::from_auth(AuthContext {
        member_id: Some("Admin".into()),
        primary_role: Some("admin".into()),
        roles: BTreeSet::from(["admin".to_string()]),
        ..Default::default()
    });
    let call_mcp = async |name: &str, args: serde_json::Value| {
        let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":name,"arguments":args}});
        let McpOutcome::Reply(resp) = service.dispatch(&admin, &req, 100.).await else {
            panic!("expected native MCP reply")
        };
        resp["result"].clone()
    };

    let propose_err = call_mcp(
        "replan_node",
        json!({
            "action": "propose",
            "target_node_id": "n",
            "child_specs": [{"node_id": "n_c1", "statement": "True"}],
            "glue_proof": "exact n_c1",
            "rationale": "fixture",
        }),
    )
    .await;
    assert_eq!(propose_err["isError"], true, "{propose_err}");
    assert!(
        propose_err["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("external verifier is not configured"),
        "{propose_err}"
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM replan_proposals")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(count, 0);
    sqlx::query("INSERT INTO replan_proposals(proposal_id,task_id,target_node_id,proposer_member,child_specs,glue_proof,rationale,target_version,created_at) VALUES ('p','r','n','Ada','[{\"node_id\":\"n_c1\",\"statement\":\"True\"}]','exact n_c1','test',1,1)").execute(pool.pool()).await.unwrap();
    let planner_svc = pm_service::PlannerWriteService::new(repo.clone());
    let actor = |who: &str| PlannerActor {
        role: "planner".into(),
        member_id: Some(who.into()),
    };
    assert!(matches!(
        planner_svc
            .approve_replan_proposal(&actor("Plan"), None, "p", "", 2.)
            .await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    let reject = |who: &str| {
        let svc = pm_service::PlannerWriteService::new(repo.clone());
        let who_actor = actor(who);
        async move {
            svc.reject_replan_proposal(
                &who_actor,
                RejectReplanProposalInput {
                    proposal_id: "p".into(),
                    review_note: String::new(),
                    small_case: String::new(),
                    counterexample: String::new(),
                },
                2.,
            )
            .await
        }
    };
    let (a, b) = tokio::join!(reject("Plan"), reject("Other"));
    let winner = match (a, b) {
        (Ok(w), Err(DomainError::Conflict(_))) | (Err(DomainError::Conflict(_)), Ok(w)) => w,
        pair => panic!("one review must commit: {pair:?}"),
    };
    let row: (String, String) =
        sqlx::query_as("SELECT status,reviewed_by FROM replan_proposals WHERE proposal_id='p'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(row.0, "REJECTED");
    assert_eq!(winner.reviewed_by, row.1);
    let retired_call = async |name: &str, args: serde_json::Value| {
        let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":name,"arguments":args}});
        let McpOutcome::Reply(resp) = service.dispatch(&admin, &req, 100.).await else {
            panic!("expected native MCP reply")
        };
        resp
    };
    let secret = format!("pmi_{}", "a".repeat(24));
    for bad in [
        json!({"request_key":"k1","body":"pause","audience":"human","action":"pause"}),
        json!({"request_key":"k2","body":"pause","audience":"agent","action":"pause","task_id":"r"}),
        json!({"request_key":"k3","body":secret,"audience":"agent"}),
    ] {
        let res = retired_call("publish_global_notice", bad.clone()).await;
        assert_eq!(res["error"]["code"], -32602, "{bad} => {res}");
    }
    let bad_rev = retired_call(
        "review_replan_proposal",
        json!({"proposal_id":"p","decision":"maybe"}),
    )
    .await;
    assert_eq!(bad_rev["error"]["code"], -32602, "{bad_rev}");

    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports) VALUES
         ('r','child','n','OPEN','True','[]'),
         ('r','ext',NULL,'DECOMPOSED','True','[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query("INSERT INTO node_edges(task_id,parent_id,child_id) VALUES ('r','ext','child')")
        .execute(pool.pool())
        .await
        .unwrap();
    let keep_no_glue = call_mcp(
        "replan_node",
        json!({"node_id":"n","keep_children":["child"]}),
    )
    .await;
    assert_eq!(keep_no_glue["isError"], true, "{keep_no_glue}");
    assert!(
        keep_no_glue["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("glue_proof"),
        "{keep_no_glue}"
    );
    let keep_err = call_mcp(
        "replan_node",
        json!({"node_id":"n","keep_children":["child"],"glue_proof":"exact child"}),
    )
    .await;
    assert_eq!(keep_err["isError"], true, "{keep_err}");
    assert!(
        keep_err["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("external verifier is not configured"),
        "{keep_err}"
    );
    let shared_err = call_mcp("replan_node", json!({"node_id":"n"})).await;
    assert_eq!(shared_err["isError"], true, "{shared_err}");
    assert!(
        shared_err["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("shared by an active parent"),
        "{shared_err}"
    );

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn skeleton_scope_agrees_for_direct_and_automatic_claims() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
           VALUES ('t','Demo.T','True','[]','lean'), ('u','Demo.U','True','[]','lean');
           INSERT INTO nodes(task_id,node_id,status,statement,imports,difficulty,version) VALUES
           ('t','p','DECOMPOSED','True','[]','normal',1),
           ('t','q','DECOMPOSED','True','[]','normal',1),
           ('t','r','DECOMPOSED','True','[]','normal',1),
           ('t','old','OPEN','True','[]','normal',1),
           ('t','new','OPEN','True','[]','normal',1),
           ('t','hard','OPEN','True','[]','hard',1),
           ('t','edited','OPEN','True','[]','normal',2),
           ('t','low','OPEN','True','[]','normal',1),
           ('u','foreign','OPEN','True','[]','normal',1);
           INSERT INTO contribution_sessions(task_id,node_id,lease_epoch,agent_id,member_key,model_id,started_at,last_activity_at,outcome)
           SELECT 't',node_id,1,'maker','maker','gpt-6-luna',1,2,'DECOMPOSED' FROM nodes WHERE status='DECOMPOSED';
           INSERT INTO submission_receipts(operation,member_id,agent_id,node_id,lease_epoch,submission_id,request_digest,result_json)
           VALUES ('submit_skeleton','maker','maker','p',1,'1','a','{"children":[{"node_id":"new"},{"node_id":"hard"},{"node_id":"edited"},{"node_id":"foreign"}]}'),
                  ('submit_skeleton','maker','maker','q',1,'2','b','{"author_tier":"B","holes":[{"node_id":"old"}]}'),
                  ('submit_skeleton','maker','maker','r',1,'3','c','{"author_tier":"C","holes":[{"node_id":"low"}]}');"#,
    ).execute(pool.pool()).await.unwrap();
    let repo = PgRepositories::new(pool.clone());
    let tiers = TierConfig::new(
        repo.init_model_tiers(&[], &Default::default())
            .await
            .unwrap(),
    );
    let live = LiveService::new((), (), &Default::default(), tiers.clone());
    let planner = Arc::new(
        RepositoryPlannerTools::new(repo.clone(), "lean")
            .with_workbench(pm_service::WorkbenchService::new(repo.clone(), tiers)),
    );
    let service = McpService::new(
        repo,
        McpConfig {
            model_tiers: live.model_tier_catalog(),
            ..Default::default()
        }
        .with_planner_tools(planner),
    );
    let session = McpSession::from_auth(AuthContext {
        member_id: Some("Ada".into()),
        primary_role: Some("prover".into()),
        roles: BTreeSet::from(["prover".into()]),
        ..Default::default()
    });
    let claim = async |model: &str, mut args: Value| {
        args["model_id"] = json!(model);
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"claim_node","arguments":args}});
        let McpOutcome::Reply(reply) = service.dispatch(&session, &request, 1_700_000_000.).await
        else {
            panic!("expected MCP reply");
        };
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        if reply["result"]["isError"] == true {
            return Err(text.to_owned());
        }
        Ok(serde_json::from_str::<Value>(text).unwrap())
    };
    for node in ["foreign", "hard", "edited", "low"] {
        let error = claim("glm-5.3", json!({"node_id":node})).await.unwrap_err();
        assert!(error.contains("higher-tier skeleton"), "{node}: {error}");
    }
    assert_eq!(
        claim("unknown", json!({"node_id":"old"})).await.unwrap()["node_id"],
        "old"
    );
    assert_eq!(claim("glm-5.3", json!({})).await.unwrap()["node_id"], "new");
    assert_eq!(
        claim("unknown", json!({})).await.unwrap()["dispatched"],
        false
    );
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn open_nodes_pages_survive_claiming_the_cursor_node() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ('toy','Demo.Toy','True','[]','lean'), ('other','Demo.Other','True','[]','lean');
         INSERT INTO nodes(task_id,node_id,status,statement,imports) VALUES
         ('toy','z','OPEN','True','[]'), ('other','x','OPEN','True','[]'),
         ('toy','pruned','PRUNED','True','[]'), ('toy','a','OPEN','True','[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let service = McpService::new(PgRepositories::new(pool.clone()), McpConfig::default());
    let session = McpSession::from_auth(AuthContext {
        member_id: Some("Ada".into()),
        primary_role: Some("prover".into()),
        roles: BTreeSet::from(["prover".into()]),
        ..Default::default()
    });
    let list = async |mut args: Value| {
        args["view"] = json!("open_nodes");
        args["task_id"] = json!("toy");
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"list_work","arguments":args}});
        let McpOutcome::Reply(reply) = service.dispatch(&session, &request, 100.).await else {
            panic!("expected MCP reply");
        };
        let result = &reply["result"];
        let text = result["content"][0]["text"].as_str().unwrap();
        if result["isError"] == true {
            return Err(text.to_owned());
        }
        Ok(serde_json::from_str::<Value>(text).unwrap())
    };

    let all = list(json!({})).await.unwrap();
    assert_eq!(all["nodes"].as_array().unwrap().len(), 2);
    assert!(all.get("next_after_node_id").is_none());
    let first = list(json!({"limit":1})).await.unwrap();
    assert_eq!(first["nodes"], json!([all["nodes"][0]]));
    assert_eq!(first["next_after_node_id"], "z");
    sqlx::query("UPDATE nodes SET status='LEASED', claimed_by='Bob', lease_expires_at=300 WHERE node_id='z'")
        .execute(pool.pool()).await.unwrap();
    let last = list(json!({"limit":1,"after_node_id":first["next_after_node_id"]}))
        .await
        .unwrap();
    assert_eq!(last["nodes"], json!([all["nodes"][1]]));
    assert_eq!(last["next_after_node_id"], Value::Null);
    let other = list(json!({"limit":1,"after_node_id":"x"})).await.unwrap();
    assert_eq!(other["nodes"], json!([]));
    assert!(list(json!({"after_node_id":"z"}))
        .await
        .unwrap_err()
        .contains("requires limit"));
    assert!(list(json!({"limit":1,"after_node_id":"  "}))
        .await
        .unwrap_err()
        .contains("after_node_id"));
    for bad in [json!(0), json!(-1), json!(201), json!(1.5)] {
        assert!(list(json!({"limit":bad}))
            .await
            .unwrap_err()
            .contains("limit"));
    }
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn manage_task_checks_expected_co_planners() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
         VALUES ('t','Demo','True','[]','lean','owner')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool);
    let planner = Arc::new(RepositoryPlannerTools::new(repo.clone(), "lean"));
    let service = McpService::new(repo, McpConfig::default().with_planner_tools(planner));
    let session = McpSession::from_auth(AuthContext {
        member_id: Some("owner".into()),
        primary_role: Some("planner".into()),
        roles: BTreeSet::from(["planner".into()]),
        ..Default::default()
    });
    for (args, error) in [
        (
            json!({"expected_co_planners":[]}),
            Some("expected_co_planners requires a co_planners update"),
        ),
        (
            json!({"expected_co_planners":null,"co_planners":["bob"]}),
            Some("expected_co_planners must be a list"),
        ),
        (
            json!({"expected_co_planners":[3],"co_planners":["bob"]}),
            Some("expected_co_planners must contain strings"),
        ),
        (
            json!({"expected_co_planners":[],"co_planners":["bob"]}),
            None,
        ),
        (
            json!({"expected_co_planners":[],"co_planners":[]}),
            Some("task co_planners changed during policy update"),
        ),
    ] {
        let mut args = args;
        args["action"] = json!("update_policy");
        args["task_id"] = json!("t");
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"manage_task","arguments":args}});
        let McpOutcome::Reply(reply) = service.dispatch(&session, &request, 1_700_000_000.).await
        else {
            panic!("expected MCP reply");
        };
        assert_eq!(reply["result"]["isError"], error.is_some(), "{reply}");
        if let Some(message) = error {
            assert_eq!(reply["result"]["content"][0]["text"], message);
        }
    }
    cleanup.finish().await;
}
