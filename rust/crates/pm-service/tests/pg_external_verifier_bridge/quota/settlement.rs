#[tokio::test]
async fn draft_excluded_and_exhausted_or_timeout_reopens_without_math_failure() {
    let Some(r) = rig().await else { return };
    let s = service(&r, true);
    r.task("t").await;
    let ada = prover_session("Ada", "1");
    for node in ["timeout", "exhausted"] {
        r.open_node("t", node).await;
        r.claim(node, "Ada:1", "Ada", T0, 60.).await;
        let draft = assert_tool_ok_json(
            &mcp_call_tool(
                &s,
                &ada,
                "submit_proof",
                json!({"node_id":node,"proof_body":"by trivial","mode":"draft"}),
                T0 + 0.5,
            )
            .await,
        );
        assert!(draft.get("release_action").is_none());
        let id = draft["job_id"].as_str().unwrap();
        assert_tool_error_text(
            &mcp_call_tool(&s, &ada, "manage_lease", release(id), T0 + 0.6).await,
        );
        r.settle_job(id, r#"{"ok":true}"#, T0 + 0.7).await;
        let job = final_job(&s, node, "1").await;
        if node == "exhausted" {
            let id = job["job_id"].as_str().unwrap();
            assert_tool_ok_json(
                &mcp_call_tool(&s, &ada, "manage_lease", release(id), T0 + 2.).await,
            );
            *r.api.poll_result.lock().unwrap() = TrustedJobStatus::Exhausted;
        } else {
            r.api.set_completed("infra_fault", false, Some("timeout"));
        }
        assert_eq!(r.bridge.reconcile_pending_mcp_jobs(T0 + 3.).await, 1);
        let run: (String, i32, String) = sqlx::query_as(
            "SELECT v.execution_class,v.counts_toward_job_outcome,s.outcome
             FROM verifications v JOIN contribution_sessions s USING(node_id,lease_epoch)
             WHERE v.node_id=$1 AND v.tier='L1'",
        )
        .bind(node)
        .fetch_one(r.pool.pool())
        .await
        .unwrap();
        assert_eq!(
            run,
            (
                if node == "timeout" {
                    "TRANSPORT"
                } else {
                    "ENV_FAULT"
                }
                .into(),
                0,
                "RELEASED".into()
            )
        );
        r.claim(node, "Bob:1", "Bob", T0 + 4., 60.).await;
    }
    r.finish().await;
}

#[tokio::test]
async fn disconnected_instance_implicit_final_retains_session_and_can_settle_with_gate_off() {
    use pm_data::AccountAdminRepository;
    let Some(r) = rig().await else { return };
    r.task("t").await;
    r.open_node("t", "n").await;
    sqlx::query("INSERT INTO prover_instances(member_id,slot,agent_id,session_hash,last_seen_at) VALUES ('Ada',1,'Ada:1','fixture',1700500000)")
        .execute(r.pool.pool()).await.unwrap();
    r.claim("n", "Ada:1", "Ada", T0, 60.).await;
    let mut ada = prover_session("Ada", "1");
    ada.instance_session = Some("fixture".into());
    ada.auth.instance_enabled = Some(true);
    let s = service(&r, true);
    let job = assert_tool_ok_json(
        &mcp_call_tool(
            &s,
            &ada,
            "submit_proof",
            mcp_submit_args("n", "Ada:1", "by trivial", None, None),
            T0 + 1.,
        )
        .await,
    );
    let id = job["job_id"].as_str().unwrap();
    let mut wrong = ada.clone();
    wrong.instance_session = Some("different".into());
    assert_eq!(
        mcp_call_tool(&s, &wrong, "manage_lease", release(id), T0 + 2.).await["error"]["code"],
        -32003
    );
    assert_tool_ok_json(&mcp_call_tool(&s, &ada, "manage_lease", release(id), T0 + 3.).await);
    r.repo.prover_pulse("fixture", true, T0 + 4.).await.unwrap();
    r.api.set_completed("passed", true, None);
    let disabled = service(&r, false);
    let mut human = prover_session("Ada", "1");
    human.auth.agent_id = None;
    let reply = disabled
        .get_verification_job_http(&human, id, T0 + 9000.)
        .await
        .unwrap();
    assert_eq!(reply["result"]["verified"], true);
    assert_eq!(reply["quota_released_early"], true);
    let author:(String,String,String)=sqlx::query_as(
        "SELECT n.contributor,s.member_key,s.outcome FROM nodes n JOIN contribution_sessions s USING(node_id,lease_epoch) WHERE n.node_id='n'")
        .fetch_one(r.pool.pool()).await.unwrap();
    assert_eq!(author, ("Ada:1".into(), "Ada".into(), "VERIFIED".into()));
    r.finish().await;
}
