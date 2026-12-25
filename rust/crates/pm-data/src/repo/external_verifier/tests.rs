#[test]
fn reserve_external_job_rechecks_existing_key_after_node_lock_before_insert() {
    let source = include_str!("../external_verifier.rs");
    let impl_start = source
        .find("impl ExternalVerifierRepository for PgRepositories")
        .expect("PgRepositories impl present");
    let impl_body = &source[impl_start..];
    let fn_start = impl_body
        .find("async fn reserve_external_job(")
        .expect("reserve_external_job impl present");
    let fn_end = impl_body[fn_start..]
        .find("async fn replace_decomposition_plan(")
        .expect("reserve_external_job end boundary");
    let body = &impl_body[fn_start..fn_start + fn_end];

    let node_lock_pos = body
        .find("FROM nodes WHERE node_id = $1 FOR UPDATE")
        .expect("node FOR UPDATE lock present");
    let after_lock = &body[node_lock_pos..];
    let recheck_pos = after_lock
        .find("find_external_job_for_req_in_tx")
        .expect("post-lock MVCC replay lookup must exist before INSERT");
    let insert_pos = after_lock
        .find("INSERT INTO external_verification_jobs")
        .expect("INSERT INTO external_verification_jobs present");
    assert!(
        recheck_pos < insert_pos,
        "expected post-lock MVCC lookup ({recheck_pos}) before INSERT ({insert_pos})"
    );
}
