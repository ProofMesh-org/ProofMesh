#![allow(dead_code)]

//! Shared PostgreSQL 16 test fixture and seeding helpers for `pm-service` MCP integration tests.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use pm_data::{
    queue_channel_for_schema, DataError, McpProverRepository, McpReadRepository,
    NodeWriteRepository, PgPoolConfig, PgPoolHandle, PgRepositories,
};
use pm_domain::{
    ClaimNextNodeRequest, ClaimNodeRequest, ClaimedNodeLease, CommitDecompositionOutcome,
    CommitDecompositionRequest, CommitVerifiedProofOutcome, CommitVerifiedProofRequest,
    EnqueueVerificationJobRequest, FailureHistoryPage, LeaseStatusRecord, ListFailureHistoryQuery,
    ListNotesQuery, LockedNodeSnapshot, MemberLeaseItem, OpenNodeItem, PostNoteRequest,
    PublicVerificationJobRecord, RenewLeaseRequest, ReportFailureOutcome, ReportFailureRequest,
    ReportPresenceRequest, SaveCheckpointOutcome, SaveCheckpointRequest, SearchVerifiedLemmasQuery,
    SubmissionReceiptKey, SubmissionReceiptOutcome, TaskNoteRecord, TaskOverviewBundle,
    TaskScopeRecord, VerificationJobOwner, VerifiedLemmaRecord,
};
use serde_json::Value;

/// Build a `PgRepositories` backed by a lazy pool that never connects to PostgreSQL.
///
/// Used only by pure protocol/schema/RBAC/catalog tests that never issue queries.
pub fn lazy_pg_repo() -> PgRepositories {
    let pool = PgPoolHandle::connect_lazy(&PgPoolConfig::new("postgresql://127.0.0.1:1/unused"))
        .expect("valid lazy pool config");
    PgRepositories::new(pool)
}

fn test_dsn() -> Option<String> {
    let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    match std::env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => Some(dsn),
        _ if required => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
        }
        _ => None,
    }
}

pub struct PgMcpFixture {
    dsn: String,
    pub pool: PgPoolHandle,
    pub repo: PgRepositories,
    schema: String,
}

impl PgMcpFixture {
    pub async fn new() -> Option<Self> {
        let dsn = test_dsn()?;
        let admin = PgPoolHandle::connect(&PgPoolConfig {
            max_connections: 1,
            ..PgPoolConfig::new(&dsn)
        })
        .await
        .unwrap();
        let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(admin.pool())
            .await
            .unwrap();
        let schema = format!("pm_mcp_{suffix}");
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(admin.pool())
            .await
            .unwrap();
        admin.close().await;

        let pool = PgPoolHandle::connect(&PgPoolConfig {
            max_connections: 4,
            ..PgPoolConfig::new(&dsn).with_schema(&schema)
        })
        .await
        .unwrap();
        pm_data::apply_schema_migrations(
            &pool,
            &pm_data::load_schema_bundle().unwrap(),
            1_700_000_000.0,
        )
        .await
        .unwrap();
        let repo = PgRepositories::new(pool.clone())
            .with_notify_channel(queue_channel_for_schema(Some(&schema)));
        Some(Self {
            dsn,
            pool,
            repo,
            schema,
        })
    }

    pub async fn finish(self) {
        self.pool.close().await;
        let admin = PgPoolHandle::connect(&PgPoolConfig {
            max_connections: 1,
            ..PgPoolConfig::new(&self.dsn)
        })
        .await
        .unwrap();
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(admin.pool())
            .await
            .unwrap();
        admin.close().await;
    }

    pub async fn seed_task(&self, task: TaskSeed) {
        let imports_json = serde_json::to_string(&task.imports).unwrap();
        let allowed_json = serde_json::to_string(&task.allowed_imports).unwrap();
        let tags_json = serde_json::to_string(&task.tags).unwrap();
        sqlx::query(
            "INSERT INTO tasks(
                 task_id, module_name, frozen_statement, imports, backend, status,
                 merged_source, allowed_imports, priority, tags, dispatch_enabled
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        )
        .bind(&task.task_id)
        .bind(&task.module_name)
        .bind(&task.frozen_statement)
        .bind(&imports_json)
        .bind(&task.backend)
        .bind(&task.status)
        .bind(&task.merged_source)
        .bind(&allowed_json)
        .bind(task.priority)
        .bind(&tags_json)
        .bind(i32::from(task.dispatch_enabled))
        .execute(self.pool.pool())
        .await
        .unwrap();
    }

    pub async fn seed_simple_task(&self, task_id: &str, priority: i32) {
        self.seed_task(TaskSeed {
            task_id: task_id.into(),
            priority,
            ..Default::default()
        })
        .await;
    }

    pub async fn seed_node(&self, node: NodeSeed) {
        let imports_json = serde_json::to_string(&node.imports).unwrap();
        let depends_json = serde_json::to_string(&node.depends_on).unwrap();
        sqlx::query(
            "INSERT INTO nodes(
                 node_id, task_id, parent_node_id, statement, imports, version,
                 dispatch_paused, status, difficulty, min_tier, preferred_tier,
                 claimed_by, lease_expires_at, initial_activity_deadline_at,
                 lease_epoch, verified_body, draft_checkpoint, contributor,
                 session_deadline_at, max_verify_attempts, verify_attempts_used,
                 planner_guidance, depends_on
             ) VALUES (
                 $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12,
                 $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23
             )",
        )
        .bind(&node.node_id)
        .bind(&node.task_id)
        .bind(&node.parent_node_id)
        .bind(&node.statement)
        .bind(&imports_json)
        .bind(node.version)
        .bind(i32::from(node.dispatch_paused))
        .bind(&node.status)
        .bind(&node.difficulty)
        .bind(&node.min_tier)
        .bind(&node.preferred_tier)
        .bind(&node.claimed_by)
        .bind(node.lease_expires_at)
        .bind(node.initial_activity_deadline_at)
        .bind(node.lease_epoch)
        .bind(&node.verified_body)
        .bind(&node.draft_checkpoint)
        .bind(&node.contributor)
        .bind(node.session_deadline_at)
        .bind(node.max_verify_attempts)
        .bind(node.verify_attempts_used)
        .bind(&node.planner_guidance)
        .bind(&depends_json)
        .execute(self.pool.pool())
        .await
        .unwrap();
    }

    pub async fn seed_simple_node(&self, task_id: &str, node_id: &str, statement: &str) {
        self.seed_node(NodeSeed {
            task_id: task_id.into(),
            node_id: node_id.into(),
            statement: statement.into(),
            ..Default::default()
        })
        .await;
    }

    pub async fn seed_edge(&self, task_id: &str, parent_id: &str, child_id: &str) {
        sqlx::query("INSERT INTO node_edges(task_id, parent_id, child_id) VALUES ($1, $2, $3)")
            .bind(task_id)
            .bind(parent_id)
            .bind(child_id)
            .execute(self.pool.pool())
            .await
            .unwrap();
    }

    pub async fn seed_negative_cache(&self, entry: NegativeCacheSeed) {
        if let Some(id) = entry.id {
            sqlx::query(
                "INSERT INTO negative_cache(
                     id, node_id, version, failure_class, strategy_fingerprint, tried_approach,
                     lean_error_digest, verifiable_fact, recommended_action, member_key,
                     model_family, compiler_fact, compiler_digest, count_counterexample
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
            )
            .bind(id)
            .bind(&entry.node_id)
            .bind(entry.version)
            .bind(&entry.failure_class)
            .bind(&entry.strategy_fingerprint)
            .bind(&entry.tried_approach)
            .bind(&entry.lean_error_digest)
            .bind(&entry.verifiable_fact)
            .bind(&entry.recommended_action)
            .bind(&entry.member_key)
            .bind(&entry.model_family)
            .bind(&entry.compiler_fact)
            .bind(&entry.compiler_digest)
            .bind(&entry.count_counterexample)
            .execute(self.pool.pool())
            .await
            .unwrap();
            sqlx::query(
                "SELECT setval(pg_get_serial_sequence('negative_cache', 'id'), \
                 (SELECT COALESCE(MAX(id), 1) FROM negative_cache), true)",
            )
            .execute(self.pool.pool())
            .await
            .unwrap();
        } else {
            sqlx::query(
                "INSERT INTO negative_cache(
                     node_id, version, failure_class, strategy_fingerprint, tried_approach,
                     lean_error_digest, verifiable_fact, recommended_action, member_key,
                     model_family, compiler_fact, compiler_digest, count_counterexample
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
            )
            .bind(&entry.node_id)
            .bind(entry.version)
            .bind(&entry.failure_class)
            .bind(&entry.strategy_fingerprint)
            .bind(&entry.tried_approach)
            .bind(&entry.lean_error_digest)
            .bind(&entry.verifiable_fact)
            .bind(&entry.recommended_action)
            .bind(&entry.member_key)
            .bind(&entry.model_family)
            .bind(&entry.compiler_fact)
            .bind(&entry.compiler_digest)
            .bind(&entry.count_counterexample)
            .execute(self.pool.pool())
            .await
            .unwrap();
        }
    }

    pub async fn seed_public_job(
        &self,
        job_id: &str,
        node_id: &str,
        authenticated_member: Option<&str>,
        status: &str,
    ) {
        let member = authenticated_member.unwrap_or("system");
        sqlx::query(
            "INSERT INTO public_verification_jobs(
                 job_id, operation, member_id, authenticated_member, agent_id, node_id,
                 node_version, lease_epoch, submission_id, request_digest,
                 explicit_submission, status
             ) VALUES ($1, 'verify_draft', $2, $3, $2, $4, 1, 1, $1, '', 1, $5)",
        )
        .bind(job_id)
        .bind(member)
        .bind(authenticated_member)
        .bind(node_id)
        .bind(status)
        .execute(self.pool.pool())
        .await
        .unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn seed_note(
        &self,
        note_id: Option<i64>,
        task_id: &str,
        node_id: Option<&str>,
        author_member: &str,
        author_role: &str,
        kind: &str,
        authority: &str,
        content: &str,
        created_at: f64,
    ) {
        if let Some(id) = note_id {
            sqlx::query(
                "INSERT INTO task_notes(
                     note_id, task_id, node_id, author_member, author_role,
                     kind, authority, content, created_at
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
            )
            .bind(id)
            .bind(task_id)
            .bind(node_id)
            .bind(author_member)
            .bind(author_role)
            .bind(kind)
            .bind(authority)
            .bind(content)
            .bind(created_at)
            .execute(self.pool.pool())
            .await
            .unwrap();
            sqlx::query(
                "SELECT setval(pg_get_serial_sequence('task_notes', 'note_id'), \
                 (SELECT COALESCE(MAX(note_id), 1) FROM task_notes), true)",
            )
            .execute(self.pool.pool())
            .await
            .unwrap();
        } else {
            sqlx::query(
                "INSERT INTO task_notes(
                     task_id, node_id, author_member, author_role,
                     kind, authority, content, created_at
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            )
            .bind(task_id)
            .bind(node_id)
            .bind(author_member)
            .bind(author_role)
            .bind(kind)
            .bind(authority)
            .bind(content)
            .bind(created_at)
            .execute(self.pool.pool())
            .await
            .unwrap();
        }
    }

    pub async fn seed_failure_aggregate(&self, agg: FailureAggregateSeed) {
        let member_keys = serde_json::to_string(&agg.member_keys).unwrap();
        let node_ids = serde_json::to_string(&agg.node_ids).unwrap();
        let paused_node_ids = serde_json::to_string(&agg.paused_node_ids).unwrap();
        sqlx::query(
            "INSERT INTO failure_aggregates(
                 aggregate_id, task_id, node_version, failure_class, prerequisite, status,
                 failure_count, streak_count, member_keys, node_ids, paused_node_ids,
                 pause_threshold, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
        )
        .bind(agg.aggregate_id)
        .bind(&agg.task_id)
        .bind(agg.node_version)
        .bind(&agg.failure_class)
        .bind(&agg.prerequisite)
        .bind(&agg.status)
        .bind(agg.failure_count)
        .bind(agg.streak_count)
        .bind(&member_keys)
        .bind(&node_ids)
        .bind(&paused_node_ids)
        .bind(agg.pause_threshold)
        .bind(agg.created_at)
        .bind(agg.updated_at)
        .execute(self.pool.pool())
        .await
        .unwrap();
        sqlx::query(
            "SELECT setval(pg_get_serial_sequence('failure_aggregates', 'aggregate_id'), \
             (SELECT COALESCE(MAX(aggregate_id), 1) FROM failure_aggregates), true)",
        )
        .execute(self.pool.pool())
        .await
        .unwrap();
    }

    pub async fn seed_replan_proposal(&self, prop: ReplanProposalSeed) {
        sqlx::query(
            "INSERT INTO replan_proposals(
                 proposal_id, task_id, target_node_id, proposer_member, status,
                 child_specs, glue_proof, rationale, target_version, created_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(&prop.proposal_id)
        .bind(&prop.task_id)
        .bind(&prop.target_node_id)
        .bind(&prop.proposer_member)
        .bind(&prop.status)
        .bind(&prop.child_specs)
        .bind(&prop.glue_proof)
        .bind(&prop.rationale)
        .bind(prop.target_version)
        .bind(prop.created_at)
        .execute(self.pool.pool())
        .await
        .unwrap();
    }

    pub async fn seed_exploration_settings(
        &self,
        task_id: &str,
        enabled: bool,
        max_active: i32,
        draft_limit: i32,
        drafts_used: i32,
    ) {
        sqlx::query(
            "INSERT INTO exploration_settings(
                 task_id, enabled, max_active, draft_limit, drafts_used
             ) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(task_id)
        .bind(i32::from(enabled))
        .bind(max_active)
        .bind(draft_limit)
        .bind(drafts_used)
        .execute(self.pool.pool())
        .await
        .unwrap();
    }

    pub async fn seed_exploration_decision(
        &self,
        task_id: &str,
        node_id: &str,
        version: i32,
        obstacle: &str,
    ) {
        sqlx::query(
            "INSERT INTO exploration_decisions(task_id, node_id, version, obstacle)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(task_id)
        .bind(node_id)
        .bind(version)
        .bind(obstacle)
        .execute(self.pool.pool())
        .await
        .unwrap();
    }
}

#[derive(Debug, Clone)]
pub struct TaskSeed {
    pub task_id: String,
    pub module_name: String,
    pub frozen_statement: String,
    pub imports: Vec<String>,
    pub backend: String,
    pub status: String,
    pub merged_source: Option<String>,
    pub allowed_imports: Vec<String>,
    pub priority: i32,
    pub tags: Vec<String>,
    pub dispatch_enabled: bool,
}

impl Default for TaskSeed {
    fn default() -> Self {
        Self {
            task_id: String::new(),
            module_name: String::new(),
            frozen_statement: "True".into(),
            imports: Vec::new(),
            backend: "lean".into(),
            status: "ACTIVE".into(),
            merged_source: None,
            allowed_imports: Vec::new(),
            priority: 10,
            tags: Vec::new(),
            dispatch_enabled: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct NodeSeed {
    pub node_id: String,
    pub task_id: String,
    pub parent_node_id: Option<String>,
    pub statement: String,
    pub imports: Vec<String>,
    pub version: i32,
    pub dispatch_paused: bool,
    pub status: String,
    pub difficulty: String,
    pub min_tier: Option<String>,
    pub preferred_tier: Option<String>,
    pub claimed_by: Option<String>,
    pub lease_expires_at: Option<f64>,
    pub initial_activity_deadline_at: Option<f64>,
    pub lease_epoch: i32,
    pub verified_body: Option<String>,
    pub draft_checkpoint: Option<String>,
    pub contributor: Option<String>,
    pub session_deadline_at: Option<f64>,
    pub max_verify_attempts: Option<i32>,
    pub verify_attempts_used: i32,
    pub planner_guidance: String,
    pub depends_on: Vec<String>,
}

impl Default for NodeSeed {
    fn default() -> Self {
        Self {
            node_id: String::new(),
            task_id: String::new(),
            parent_node_id: None,
            statement: "True".into(),
            imports: Vec::new(),
            version: 1,
            dispatch_paused: false,
            status: "OPEN".into(),
            difficulty: "normal".into(),
            min_tier: None,
            preferred_tier: None,
            claimed_by: None,
            lease_expires_at: None,
            initial_activity_deadline_at: None,
            lease_epoch: 0,
            verified_body: None,
            draft_checkpoint: None,
            contributor: None,
            session_deadline_at: None,
            max_verify_attempts: None,
            verify_attempts_used: 0,
            planner_guidance: String::new(),
            depends_on: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct NegativeCacheSeed {
    pub id: Option<i64>,
    pub node_id: String,
    pub version: i32,
    pub failure_class: String,
    pub strategy_fingerprint: String,
    pub tried_approach: String,
    pub lean_error_digest: String,
    pub verifiable_fact: String,
    pub recommended_action: String,
    pub member_key: String,
    pub model_family: String,
    pub compiler_fact: String,
    pub compiler_digest: String,
    pub count_counterexample: Option<String>,
}

impl Default for NegativeCacheSeed {
    fn default() -> Self {
        Self {
            id: None,
            node_id: String::new(),
            version: 1,
            failure_class: "LOCAL_STUCK".into(),
            strategy_fingerprint: String::new(),
            tried_approach: String::new(),
            lean_error_digest: String::new(),
            verifiable_fact: String::new(),
            recommended_action: String::new(),
            member_key: String::new(),
            model_family: "unknown".into(),
            compiler_fact: String::new(),
            compiler_digest: String::new(),
            count_counterexample: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FailureAggregateSeed {
    pub aggregate_id: i64,
    pub task_id: String,
    pub node_version: i32,
    pub failure_class: String,
    pub prerequisite: String,
    pub status: String,
    pub failure_count: i32,
    pub streak_count: i32,
    pub member_keys: Vec<String>,
    pub node_ids: Vec<String>,
    pub paused_node_ids: Vec<String>,
    pub pause_threshold: i32,
    pub created_at: f64,
    pub updated_at: f64,
}

impl Default for FailureAggregateSeed {
    fn default() -> Self {
        Self {
            aggregate_id: 1,
            task_id: String::new(),
            node_version: 1,
            failure_class: String::new(),
            prerequisite: String::new(),
            status: "OPEN".into(),
            failure_count: 0,
            streak_count: 0,
            member_keys: Vec::new(),
            node_ids: Vec::new(),
            paused_node_ids: Vec::new(),
            pause_threshold: 2,
            created_at: 80.0,
            updated_at: 90.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ReplanProposalSeed {
    pub proposal_id: String,
    pub task_id: String,
    pub target_node_id: String,
    pub proposer_member: String,
    pub status: String,
    pub child_specs: String,
    pub glue_proof: String,
    pub rationale: String,
    pub target_version: i32,
    pub created_at: f64,
}

impl Default for ReplanProposalSeed {
    fn default() -> Self {
        Self {
            proposal_id: String::new(),
            task_id: String::new(),
            target_node_id: String::new(),
            proposer_member: String::new(),
            status: "PENDING".into(),
            child_specs: "[]".into(),
            glue_proof: String::new(),
            rationale: String::new(),
            target_version: 1,
            created_at: 90.0,
        }
    }
}

/// Transparent wrapper around `PgRepositories` that records `verification_job_owners` batch sizes
/// while executing every query against real PostgreSQL 16.
#[derive(Clone)]
pub struct OwnerSpyRepo {
    inner: PgRepositories,
    owner_batches: Arc<Mutex<Vec<usize>>>,
}

impl OwnerSpyRepo {
    pub fn new(inner: PgRepositories) -> Self {
        Self {
            inner,
            owner_batches: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn owner_batches(&self) -> Vec<usize> {
        self.owner_batches.lock().unwrap().clone()
    }
}

#[async_trait]
impl McpReadRepository for OwnerSpyRepo {
    async fn list_failure_history(
        &self,
        query: &ListFailureHistoryQuery,
        now: f64,
    ) -> Result<FailureHistoryPage, DataError> {
        self.inner.list_failure_history(query, now).await
    }

    async fn get_task_scope(&self, task_id: &str) -> Result<Option<TaskScopeRecord>, DataError> {
        self.inner.get_task_scope(task_id).await
    }

    async fn get_task_overview_bundle(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Option<TaskOverviewBundle>, DataError> {
        self.inner.get_task_overview_bundle(task_id, now).await
    }

    async fn search_verified_lemmas(
        &self,
        query: &SearchVerifiedLemmasQuery,
    ) -> Result<Vec<VerifiedLemmaRecord>, DataError> {
        self.inner.search_verified_lemmas(query).await
    }
}

#[async_trait]
impl NodeWriteRepository for OwnerSpyRepo {
    async fn claim_node(&self, req: &ClaimNodeRequest) -> Result<ClaimedNodeLease, DataError> {
        self.inner.claim_node(req).await
    }

    async fn claim_next_node(
        &self,
        req: &ClaimNextNodeRequest,
    ) -> Result<Option<ClaimedNodeLease>, DataError> {
        self.inner.claim_next_node(req).await
    }

    async fn renew_lease(&self, req: &RenewLeaseRequest) -> Result<LeaseStatusRecord, DataError> {
        self.inner.renew_lease(req).await
    }

    async fn get_lease_status(
        &self,
        node_id: &str,
        agent_id: Option<&str>,
        now: f64,
    ) -> Result<Option<LeaseStatusRecord>, DataError> {
        self.inner.get_lease_status(node_id, agent_id, now).await
    }

    async fn list_open_nodes(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Vec<OpenNodeItem>, DataError> {
        self.inner.list_open_nodes(task_id, now).await
    }

    async fn list_active_leases(
        &self,
        member_key: &str,
        now: f64,
    ) -> Result<Vec<MemberLeaseItem>, DataError> {
        self.inner.list_active_leases(member_key, now).await
    }

    async fn save_checkpoint(
        &self,
        req: &SaveCheckpointRequest,
    ) -> Result<SaveCheckpointOutcome, DataError> {
        self.inner.save_checkpoint(req).await
    }

    async fn report_failure(
        &self,
        req: &ReportFailureRequest,
    ) -> Result<ReportFailureOutcome, DataError> {
        self.inner.report_failure(req).await
    }

    async fn record_or_replay_submission_receipt(
        &self,
        key: &SubmissionReceiptKey,
        request_digest: &str,
        result_json: &str,
    ) -> Result<SubmissionReceiptOutcome, DataError> {
        self.inner
            .record_or_replay_submission_receipt(key, request_digest, result_json)
            .await
    }

    async fn post_note(&self, req: &PostNoteRequest) -> Result<TaskNoteRecord, DataError> {
        self.inner.post_note(req).await
    }

    async fn list_notes(&self, query: &ListNotesQuery) -> Result<Vec<TaskNoteRecord>, DataError> {
        self.inner.list_notes(query).await
    }

    async fn report_presence(&self, req: &ReportPresenceRequest) -> Result<(), DataError> {
        self.inner.report_presence(req).await
    }

    async fn lock_nodes_ascending(
        &self,
        node_ids: &[String],
    ) -> Result<Vec<LockedNodeSnapshot>, DataError> {
        self.inner.lock_nodes_ascending(node_ids).await
    }

    async fn enqueue_verification_job(
        &self,
        req: &EnqueueVerificationJobRequest,
    ) -> Result<PublicVerificationJobRecord, DataError> {
        self.inner.enqueue_verification_job(req).await
    }

    async fn verification_job_owners(
        &self,
        ids: &[String],
    ) -> Result<Vec<VerificationJobOwner>, DataError> {
        self.owner_batches.lock().unwrap().push(ids.len());
        self.inner.verification_job_owners(ids).await
    }

    async fn get_verification_job(
        &self,
        job_id: &str,
        now: f64,
    ) -> Result<Option<PublicVerificationJobRecord>, DataError> {
        self.inner.get_verification_job(job_id, now).await
    }

    async fn commit_verified_proof(
        &self,
        req: &CommitVerifiedProofRequest,
    ) -> Result<CommitVerifiedProofOutcome, DataError> {
        self.inner.commit_verified_proof(req).await
    }

    async fn commit_decomposition(
        &self,
        req: &CommitDecompositionRequest,
    ) -> Result<CommitDecompositionOutcome, DataError> {
        self.inner.commit_decomposition(req).await
    }
}

#[async_trait]
impl McpProverRepository for OwnerSpyRepo {
    async fn prover_notice_call(
        &self,
        operation: &str,
        actor: &str,
        args: &Value,
        now: f64,
    ) -> Result<Value, DataError> {
        self.inner
            .prover_notice_call(operation, actor, args, now)
            .await
    }

    async fn prover_replan_call(
        &self,
        operation: &str,
        actor: &str,
        args: &Value,
        now: f64,
    ) -> Result<Value, DataError> {
        self.inner
            .prover_replan_call(operation, actor, args, now)
            .await
    }
}
