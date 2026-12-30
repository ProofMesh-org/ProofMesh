include!("single_leaf.rs");
include!("merge.rs");
include!("rollback.rs");

#[tokio::test]
async fn commit_verified_proof_is_atomic_idempotent_and_cas_safe() {
    let Some(f) = queue_cas_fixture("pm_vc_cas", 8).await else {
        return;
    };
    let t0 = 1_700_100_000.0;

    check_single_leaf_commit(&f, t0).await;
    check_concurrent_final_leaves(&f, t0).await;
    check_job_settlement_rollback(&f, t0).await;

    f.cleanup().await;
}
