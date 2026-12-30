const NOW: f64 = 1_700_000_100.0;
const EXPIRY: f64 = 1_800_000_000.0;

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
    let schema = format!("pm_subq_{}", hex::encode(nonce));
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

fn job_id(n: u32) -> String {
    format!("vj_{n:032x}")
}

async fn insert_task(pool: &PgPoolHandle, task_id: &str) {
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend) \
         VALUES ($1,'Demo','True','[]','lean')",
    )
    .bind(task_id)
    .execute(pool.pool())
    .await
    .unwrap();
}

async fn insert_leased(
    pool: &PgPoolHandle,
    task_id: &str,
    node_id: &str,
    agent_id: &str,
    member_key: &str,
    lease_epoch: i32,
) {
    sqlx::query(
        "INSERT INTO nodes(node_id,task_id,statement,imports,status,difficulty,claimed_by,\
         lease_expires_at,lease_epoch,model_id,model_family,harness,version) \
         VALUES ($1,$2,'True','[]','LEASED','normal',$3,$4,$5,'model','family','cli',1)",
    )
    .bind(node_id)
    .bind(task_id)
    .bind(agent_id)
    .bind(EXPIRY)
    .bind(lease_epoch)
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO contribution_sessions(task_id,node_id,node_version,lease_epoch,agent_id,\
         member_key,started_at,last_activity_at) VALUES ($1,$2,1,$3,$4,$5,$6,$7)",
    )
    .bind(task_id)
    .bind(node_id)
    .bind(lease_epoch)
    .bind(agent_id)
    .bind(member_key)
    .bind(NOW - 100.0)
    .bind(NOW - 50.0)
    .execute(pool.pool())
    .await
    .unwrap();
}

async fn insert_open(pool: &PgPoolHandle, task_id: &str, node_id: &str) {
    sqlx::query(
        "INSERT INTO nodes(node_id,task_id,statement,imports,difficulty,status) \
         VALUES ($1,$2,'2 < 3','[]','normal','OPEN')",
    )
    .bind(node_id)
    .bind(task_id)
    .execute(pool.pool())
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn reserve_job(
    repo: &PgRepositories,
    job_num: u32,
    operation: &str,
    task_id: &str,
    node_id: &str,
    agent_id: &str,
    member_key: &str,
    lease_epoch: i32,
    submission_id: &str,
    instance_session: Option<String>,
) -> String {
    let jid = job_id(job_num);
    let outcome = repo
        .reserve_external_job(&CreateExternalVerificationJobRequest {
            job_id: jid.clone(),
            operation: operation.into(),
            node_id: node_id.into(),
            task_id: task_id.into(),
            node_version: 1,
            lease_epoch,
            agent_id: agent_id.into(),
            member_id: member_key.into(),
            authenticated_member: Some(member_key.into()),
            instance_session,
            submission_id: submission_id.into(),
            explicit_submission: true,
            request_digest: format!("{:064x}", job_num),
            payload_json: "{}".into(),
            verifier_target: "trusted".into(),
            verifier_request_id: format!("pending-{job_num:016x}"),
            verifier_request_json: "{}".into(),
            lease_ttl_seconds: 1500.0,
            now: NOW,
            ..Default::default()
        })
        .await
        .expect("reserve external job succeeds");
    assert!(outcome.inserted, "job row {jid} should be newly inserted");
    jid
}

#[allow(clippy::too_many_arguments)]
fn decomp_req(
    operation: &str,
    node_id: &str,
    agent_id: &str,
    member_key: &str,
    lease_epoch: i32,
    submission_id: &str,
    child_ids: &[&str],
    shared_ids: &[&str],
    digest: &str,
) -> CommitDecompositionRequest {
    CommitDecompositionRequest {
        operation: operation.into(),
        parent_node_id: node_id.into(),
        agent_id: agent_id.into(),
        member_key: member_key.into(),
        lease_epoch: Some(lease_epoch),
        expected_version: Some(1),
        glue_proof: "True".into(),
        glue_helpers: String::new(),
        parent_imports: Vec::new(),
        children: child_ids
            .iter()
            .enumerate()
            .map(|(i, id)| ChildNodeSpec {
                node_id: (*id).to_string(),
                statement: format!("{i} + 1 = {}", i + 1),
                difficulty: "normal".into(),
                ..Default::default()
            })
            .collect(),
        shared_child_ids: shared_ids.iter().map(|s| (*s).to_string()).collect(),
        keep_child_id: None,
        keep_fallback: "rollback".into(),
        allowed_tiers: Vec::new(),
        max_active_leases_per_member: None,
        lease_ttl_seconds: 1500.0,
        initial_activity_ttl_seconds: 600.0,
        input_tokens: 0,
        output_tokens: 0,
        total_tokens: 0,
        submission_id: Some(submission_id.into()),
        request_digest: Some(digest.into()),
        now: NOW + 10.0,
    }
}
