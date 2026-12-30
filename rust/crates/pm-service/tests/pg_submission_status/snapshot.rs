type NodeRow = (
    String,
    String,
    i32,
    i32,
    Option<String>,
    Option<f64>,
    i32,
    Option<String>,
);
type JobRow = (String, String, bool, String, Option<String>, f64, f64);
type ReceiptRow = (String, String, String, String, i32, String, String, String);
type SessionRow = (
    i64,
    String,
    String,
    i32,
    String,
    String,
    Option<f64>,
    f64,
    f64,
    String,
);

#[derive(Debug, PartialEq)]
struct DbSnapshot {
    nodes: Vec<NodeRow>,
    jobs: Vec<JobRow>,
    receipts: Vec<ReceiptRow>,
    sessions: Vec<SessionRow>,
    verifications_count: i64,
}

impl DbSnapshot {
    async fn capture(pool: &PgPoolHandle) -> Self {
        let nodes = sqlx::query_as(
            "SELECT node_id, status, version, lease_epoch, claimed_by, lease_expires_at, \
             verify_attempts_used, contributor FROM nodes ORDER BY node_id",
        )
        .fetch_all(pool.pool())
        .await
        .unwrap();
        let jobs = sqlx::query_as(
            "SELECT job_id, status, pending, verifier_request_id, result_json, updated_at, created_at \
             FROM external_verification_jobs ORDER BY job_id",
        )
        .fetch_all(pool.pool())
        .await
        .unwrap();
        let receipts = sqlx::query_as(
            "SELECT operation, member_id, agent_id, node_id, lease_epoch, submission_id, \
             request_digest, result_json FROM submission_receipts \
             ORDER BY operation, member_id, agent_id, node_id, lease_epoch, submission_id",
        )
        .fetch_all(pool.pool())
        .await
        .unwrap();
        let sessions = sqlx::query_as(
            "SELECT session_id, node_id, task_id, lease_epoch, agent_id, member_key, ended_at, \
             started_at, last_activity_at, outcome FROM contribution_sessions ORDER BY session_id",
        )
        .fetch_all(pool.pool())
        .await
        .unwrap();
        let verifications_count: i64 = sqlx::query_scalar("SELECT count(*) FROM verifications")
            .fetch_one(pool.pool())
            .await
            .unwrap();
        Self {
            nodes,
            jobs,
            receipts,
            sessions,
            verifications_count,
        }
    }
}
