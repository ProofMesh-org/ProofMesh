//! Approval polling must preserve the original proposal's pruning decision.
use super::*;

#[derive(Debug, Clone, Copy)]
enum Change {
    None,
    VerifiedWhileWaiting,
    ReplacedProof,
    MissingBaseline,
}

async fn check_approval(change: Change) {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    let (service, bridge) = host(&pool, &api);
    let author = session("prover", "Contributor");
    let reviewer = PlannerActor {
        role: "planner".into(),
        member_id: Some("Planner".into()),
    };
    let verify_branch = || {
        sqlx::query(
            "UPDATE nodes SET status='VERIFIED', verified_body='by trivial',
                 contributor='Other:1', claimed_by=NULL, lease_expires_at=NULL,
                 lease_epoch=lease_epoch+1 WHERE node_id='branch'",
        )
        .execute(pool.pool())
    };
    if !matches!(change, Change::VerifiedWhileWaiting) {
        verify_branch().await.unwrap();
    }
    pass(&api);
    let proposal = call_tool(
        &service,
        &author,
        "replan_node",
        json!({"action":"propose", "node_id":"root", "keep_children":["kept"],
               "glue_proof":"by exact kept", "rationale":"remove the redundant branch"}),
        100.,
    )
    .await;
    assert_eq!(proposal["result"]["isError"], false, "{proposal}");
    let body = decode_tool_json(&proposal);
    let id = body["proposal_id"].as_str().unwrap();
    // The proposal must bind the original proof even before its first review.
    if matches!(change, Change::ReplacedProof) {
        verify_branch().await.unwrap();
    }
    let planner =
        PlannerWriteService::new(PgRepositories::new(pool.clone())).with_external_verifier(bridge);
    api.set_status(TrustedJobStatus::Pending {
        state: "queued".into(),
    });
    let pending = planner
        .approve_replan_proposal(&reviewer, Some("t"), id, "", 101.)
        .await
        .unwrap();
    assert_eq!(pending["pending"], true);
    if matches!(change, Change::MissingBaseline) {
        // Simulate a proposal created by a Host predating pruning guards.
        sqlx::query(
            "DELETE FROM submission_receipts WHERE operation='replan_proposal_prune'
             AND node_id='root' AND submission_id=$1",
        )
        .bind(id)
        .execute(pool.pool())
        .await
        .unwrap();
    } else if matches!(change, Change::VerifiedWhileWaiting) {
        verify_branch().await.unwrap();
    }
    pass(&api);
    let (_, restarted) = host(&pool, &api);
    let result = PlannerWriteService::new(PgRepositories::new(pool.clone()))
        .with_external_verifier(restarted)
        .approve_replan_proposal(&reviewer, Some("t"), id, "", 103.)
        .await;
    let state: (String, String, i32, i32) = sqlx::query_as(
        "SELECT p.status, b.status, r.version, r.replan_count
         FROM replan_proposals p, nodes b, nodes r WHERE p.proposal_id=$1
           AND b.node_id='branch' AND r.node_id='root'
           AND b.verified_body='by trivial' AND b.contributor='Other:1'",
    )
    .bind(id)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(api.enqueue_count(), 2);
    match change {
        Change::None => {
            assert_eq!(result.unwrap()["proposal_status"], "APPROVED");
            assert_eq!(state, ("APPROVED".into(), "PRUNED".into(), 2, 1));
        }
        _ => {
            assert!(
                matches!(result, Err(DomainError::Conflict(ref msg)) if msg.contains("verified")),
                "{result:?}"
            );
            assert_eq!(state, ("PENDING".into(), "VERIFIED".into(), 1, 0));
        }
    }
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn approval_rechecks_original_verified_set_after_restart() {
    check_approval(Change::VerifiedWhileWaiting).await;
}

#[tokio::test]
async fn approval_protects_a_new_proof_on_the_same_child() {
    check_approval(Change::ReplacedProof).await;
}

#[tokio::test]
async fn approval_can_prune_already_known_proofs() {
    check_approval(Change::None).await;
}

#[tokio::test]
async fn legacy_proposal_without_a_baseline_cannot_discard_verified_work() {
    check_approval(Change::MissingBaseline).await;
}
