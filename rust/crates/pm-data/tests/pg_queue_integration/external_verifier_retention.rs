//! PG16 cold payload boundary, including the actual stored (TOAST) sizes.
use super::{external_reserve_req, queue_cas_fixture, verified_req, QueueCasFixture};
use pm_data::{ExternalVerifierRepository, McpReadRepository, NodeWriteRepository};
use pm_domain::{
    ChildNodeSpec, CreateExternalVerificationJobRequest, ReplanPreflightRequest,
    SubmissionReceiptKey,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const START: f64 = 1_700_000_000.0;
const WINDOW: i64 = 86400;

async fn reserve(
    f: &QueueCasFixture,
    op: &str,
    id: usize,
    large: bool,
) -> CreateExternalVerificationJobRequest {
    let node = format!("leaf-{id}");
    let actor = format!("actor-{id}");
    f.insert_open_node("retention", &node).await;
    let now = START + (id as f64) * 100.0;
    let lease = f.claim(&node, &actor, &actor, now).await;
    let mut req = external_reserve_req(
        op,
        &format!("vj_{id:032x}"),
        &node,
        "retention",
        &actor,
        &actor,
        lease.lease_epoch,
        lease.version,
        &format!("sub-{id}"),
        now + 1.0,
    );
    let body = if large {
        (0..2048)
            .map(|n| format!("-- 合成 {n:08x}\n"))
            .collect::<String>()
            + "by trivial"
    } else {
        "by trivial".into()
    };
    let mut payload = json!({"proof_body": body, "helpers":"", "imports":["Mathlib"],
                             "tokens":[120,45,165], "nested":{"source": "keep"}, "submission_key":"keep"});
    if op == "verify_draft" {
        payload["source"] = json!(format!("-- draft\n{body}"));
    } else if op == "propose_replan" {
        req.lease_epoch = 0;
        let input = ReplanPreflightRequest {
            expected_version: None,
            target_node_id: req.node_id.clone(),
            operation: req.operation.clone(),
            keep_children: vec![],
            shared_child_ids: vec![],
            children: vec![ChildNodeSpec {
                node_id: format!("child-{id}"),
                statement: "True".into(),
                difficulty: "normal".into(),
                ..Default::default()
            }],
            glue_proof: body.clone(),
            glue_helpers: String::new(),
        };
        // Even a source-shaped field must not alter byte-exact intent replay.
        payload = json!({"input":input, "scope_digest":"original",
                         "context_digest":"context", "source":body});
    }
    req.payload_json = payload.to_string();
    req.verifier_request_json = json!({"request_id":req.verifier_request_id,
        "content_sha256":"a".repeat(64),"delivery_id":req.job_id})
    .to_string();
    assert!(f.repo.reserve_external_job(&req).await.unwrap().inserted);
    req
}

async fn size(f: &QueueCasFixture, id: &str) -> i64 {
    sqlx::query_scalar("SELECT pg_column_size(payload_json)::bigint FROM external_verification_jobs WHERE job_id = $1")
        .bind(id).fetch_one(f.pool.pool()).await.unwrap()
}

#[tokio::test]
async fn settled_bytes_history_replays_and_late_receipts() {
    let Some(f) = queue_cas_fixture("pm_cold", 3).await else {
        return;
    };
    f.insert_task("retention").await;
    let mut cases = Vec::new();
    for op in ["submit_proof", "verify_draft", "propose_replan"] {
        for large in [false, true] {
            let req = reserve(&f, op, cases.len(), large).await;
            let settled = if op == "submit_proof" {
                let mut proof = verified_req(
                    &req.node_id,
                    &req.agent_id,
                    &req.member_id,
                    req.lease_epoch,
                    req.node_version,
                    &req.submission_id,
                    &req.request_digest,
                    req.now + 1.0,
                );
                proof.proof_body = serde_json::from_str::<Value>(&req.payload_json).unwrap()
                    ["proof_body"]
                    .as_str()
                    .unwrap()
                    .into();
                f.repo
                    .commit_verified_proof_and_complete_job(
                        &proof,
                        &req.job_id,
                        &req.submission_id,
                        None,
                        proof.now,
                    )
                    .await
                    .unwrap()
            } else {
                f.repo
                    .complete_external_job(
                        &req.job_id,
                        &req.verifier_request_json,
                        r#"{"ok":true}"#,
                        false,
                        req.now + 1.0,
                    )
                    .await
                    .unwrap()
                    .unwrap()
            };
            assert!(!settled.pending);
            let key = SubmissionReceiptKey {
                operation: op.into(),
                member_id: req.member_id.clone(),
                agent_id: req.agent_id.clone(),
                node_id: req.node_id.clone(),
                lease_epoch: req.lease_epoch,
                submission_id: req.submission_id.clone(),
            };
            let snapshot = f.repo.lookup_submission_status(&key).await.unwrap();
            assert_eq!(snapshot.receipt_result_json.is_some(), op == "submit_proof");
            let bytes = size(&f, &req.job_id).await;
            cases.push((req, large, settled, key, snapshot, bytes));
        }
    }
    let groups = f.repo.external_job_retention_stats(WINDOW).await.unwrap();
    assert_eq!(groups.len(), 3);
    for (pair, op) in cases
        .chunks(2)
        .zip(["submit_proof", "verify_draft", "propose_replan"])
    {
        let g = groups.iter().find(|g| g.operation == op).unwrap();
        assert!(!g.pending);
        assert_eq!(g.status, "DONE");
        assert_eq!(g.jobs, 2);
        assert_eq!(g.payload_bytes, pair[0].5 + pair[1].5);
        assert_eq!(
            g.eligible_payload_bytes,
            if op == "propose_replan" { 0 } else { pair[1].5 }
        );
        let spacing = pair[1].2.created_at - pair[0].2.created_at;
        assert!(
            (spacing - 100.0).abs() < 1.0,
            "unexpected created_at spacing for {op}: {spacing}"
        );
        assert!(
            (g.max_age_secs - g.median_age_secs - spacing / 2.0).abs() < 0.001,
            "retention age delta mismatch for {op}: max={} median={} spacing={spacing}",
            g.max_age_secs,
            g.median_age_secs
        );
    }
    for expected in [1, 1, 0] {
        assert_eq!(
            f.repo
                .compact_settled_external_job_payloads(WINDOW, 1)
                .await
                .unwrap(),
            expected
        );
    }
    for (req, large, mut expected, key, snapshot, before) in cases {
        let id = &req.job_id;
        let after = size(&f, id).await;
        eprintln!(
            "{} large={large} pg_column_size(payload_json) {before} -> {after}",
            req.operation
        );
        let job = f.repo.get_external_job(id).await.unwrap().unwrap();
        if large && req.operation != "propose_replan" {
            assert!(after * 8 < before);
            let mut payload: Value = serde_json::from_str(&req.payload_json).unwrap();
            for field in ["source", "proof_body"] {
                if let Some(raw) = payload[field].as_str() {
                    payload[field] = json!({"compacted":true,"original_bytes":raw.len(),
                        "content_sha256":format!("{:x}", Sha256::digest(raw.as_bytes()))});
                }
            }
            assert_eq!(
                serde_json::from_str::<Value>(&job.payload_json).unwrap(),
                payload
            );
            expected.payload_json.clone_from(&job.payload_json);
        } else {
            assert_eq!(after, before);
        }
        assert_eq!(job, expected);
        assert_eq!(
            f.repo
                .get_verification_job(id, req.now)
                .await
                .unwrap()
                .unwrap(),
            expected.to_public()
        );
        assert_eq!(
            f.repo.lookup_submission_status(&key).await.unwrap(),
            snapshot
        );
        let replay = f.repo.reserve_external_job(&req).await.unwrap();
        assert!(!replay.inserted);
        assert_eq!(replay.record, expected);
        let late = f
            .repo
            .complete_external_job(
                id,
                &req.verifier_request_json,
                r#"{"ok":false}"#,
                true,
                req.now + 60.0,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(late, expected);
    }
    assert!(f
        .repo
        .external_job_retention_stats(WINDOW)
        .await
        .unwrap()
        .iter()
        .all(|g| g.eligible_payload_bytes == 0));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM verifications")
            .fetch_one(f.pool.pool())
            .await
            .unwrap(),
        6
    );
    f.cleanup().await;
}

async fn assert_held(f: &QueueCasFixture, req: &CreateExternalVerificationJobRequest) {
    let before = f.repo.get_external_job(&req.job_id).await.unwrap().unwrap();
    let groups = f.repo.external_job_retention_stats(WINDOW).await.unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].eligible_payload_bytes, 0);
    assert_eq!(groups[0].pending, before.pending);
    assert_eq!(groups[0].status, before.status);
    assert_eq!(
        f.repo
            .compact_settled_external_job_payloads(WINDOW, 10)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        f.repo.get_external_job(&req.job_id).await.unwrap().unwrap(),
        before
    );
}

#[tokio::test]
async fn holds_inconsistent_states_recent_settlement_locks_proposals_and_bad_json() {
    let Some(f) = queue_cas_fixture("pm_hold", 3).await else {
        return;
    };
    f.insert_task("retention").await;
    let req = reserve(&f, "submit_proof", 1, true).await;
    assert_held(&f, &req).await;
    // Simulate a recovery snapshot where a final still owns a VERIFYING node.
    let db = f.pool.pool();
    sqlx::query(
        "UPDATE external_verification_jobs SET status='DONE', pending=false, result_json='{}'",
    )
    .execute(db)
    .await
    .unwrap();
    assert_held(&f, &req).await;
    sqlx::query("UPDATE nodes SET status='LEASED', verifying_job_id=NULL")
        .execute(db)
        .await
        .unwrap();
    for mutation in [
        "SET pending=true",
        "SET pending=false, status='QUEUED'",
        "SET status='DONE', updated_at=extract(epoch FROM now())",
        "SET updated_at=created_at, result_json=NULL",
        "SET result_json='{}', payload_json='broken'",
        r#"SET payload_json='{"source":"a","source":"' || repeat('b', 900) || '"}'"#,
        // Replacing this already TOAST-compressed body would grow the column.
        "SET payload_json=json_build_object('proof_body',repeat('x',4096))::text",
    ] {
        sqlx::query(&format!("UPDATE external_verification_jobs {mutation}"))
            .execute(db)
            .await
            .unwrap();
        assert_held(&f, &req).await;
    }
    sqlx::query("UPDATE external_verification_jobs SET payload_json=$1")
        .bind(&req.payload_json)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO replan_proposals(proposal_id,task_id,target_node_id,proposer_member,child_specs,glue_proof,rationale,target_version,created_at)
                 VALUES ('rp','retention',$1,'actor','[]','synthetic','test',$2,$3)")
        .bind(&req.node_id).bind(req.node_version).bind(req.now).execute(db).await.unwrap();
    assert_held(&f, &req).await;
    sqlx::query("UPDATE replan_proposals SET status='REJECTED'")
        .execute(db)
        .await
        .unwrap();
    let report = f.repo.external_job_retention_stats(WINDOW).await.unwrap();
    assert_eq!(
        report[0].eligible_payload_bytes,
        size(&f, &req.job_id).await
    );
    for (seconds, limit) in [(0, 1), (-1, 1), (1, 0), (1, 257)] {
        assert!(f
            .repo
            .compact_settled_external_job_payloads(seconds, limit)
            .await
            .is_err());
    }
    for table in ["nodes", "external_verification_jobs"] {
        let mut tx = f.pool.begin_read_write().await.unwrap();
        sqlx::query(&format!("SELECT FROM {table} FOR UPDATE"))
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(
            f.repo
                .compact_settled_external_job_payloads(WINDOW, 1)
                .await
                .unwrap(),
            0
        );
        tx.rollback().await.unwrap();
    }
    assert_eq!(
        f.repo
            .compact_settled_external_job_payloads(WINDOW, 1)
            .await
            .unwrap(),
        1
    );
    f.cleanup().await;
}
