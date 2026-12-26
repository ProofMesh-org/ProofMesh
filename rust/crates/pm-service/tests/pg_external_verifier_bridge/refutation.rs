use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};

const BODY: &str = "by\n  intro h\n  exact Nat.not_succ_le_zero 0 (h 0)";

async fn setup(r: &BridgeRig) -> Value {
    r.task("t").await;
    r.open_node("t", "n").await;
    sqlx::query("UPDATE nodes SET statement = '∀ n : Nat, n + 1 ≤ 2 * n' WHERE node_id = 'n'")
        .execute(r.pool.pool())
        .await
        .unwrap();
    let lease = r.claim("n", "Ada:1", "Ada", T0, 600.0).await;
    json!({
        "mode": "refutation", "node_id": "n", "agent_id": "Ada:1",
        "lease_epoch": lease.lease_epoch, "submission_id": "neg-1", "proof_body": BODY,
    })
}

async fn submit(r: &BridgeRig, args: Value) -> Value {
    assert_tool_ok_json(
        &mcp_call_tool(
            &r.mcp_service(),
            &prover_session("Ada", "1"),
            "submit_proof",
            args,
            T0 + 1.0,
        )
        .await,
    )
}

async fn poll(r: &BridgeRig, job: &Value) -> Value {
    r.mcp_service()
        .get_verification_job_http(
            &prover_session("Ada", "1"),
            job["job_id"].as_str().unwrap(),
            T0 + 3.0,
        )
        .await
        .unwrap()
}

async fn evidence(r: &BridgeRig, caller: &McpSession, job: &Value) -> Value {
    mcp_call_tool(
        &r.mcp_service(),
        caller,
        "get_verification_job",
        json!({"job_id": job["job_id"], "include_refutation_source": true}),
        T0 + 5.0,
    )
    .await
}

fn assert_source(reply: &Value, done: &Value, source: &str) {
    assert!(!reply.to_string().contains("not_succ_le_zero"));
    let mut response = assert_tool_ok_json(reply);
    let artifact = response
        .as_object_mut()
        .unwrap()
        .remove("refutation_source")
        .unwrap();
    assert_eq!(artifact["untrusted"], true);
    assert_eq!(
        STANDARD
            .decode(artifact["lean_utf8_base64"].as_str().unwrap())
            .unwrap(),
        source.as_bytes()
    );
    assert_eq!(response, *done);
}

#[tokio::test]
async fn refutation_is_strict_replayable_private_evidence_without_proof_credit() {
    let Some(r) = rig().await else { return };
    let args = setup(&r).await;
    // Unrelated siblings may require a multi-file final merge. Only the leaf
    // under review belongs in this single-file refutation and its size check.
    for sibling in ["left", "right"] {
        r.open_node("t", sibling).await;
        sqlx::query(
            "UPDATE nodes SET status = 'VERIFIED',
             verified_body = 'by trivial -- ' || repeat('x', 1100000) WHERE node_id = $1",
        )
        .bind(sibling)
        .execute(r.pool.pool())
        .await
        .unwrap();
    }
    let job = submit(&r, args.clone()).await;
    let id = job["job_id"].as_str().unwrap();
    assert_eq!(job["operation"], "verify_refutation");
    assert_eq!(job["node_version"], 1);
    let sent = r.api.enqueued.lock().unwrap()[0].clone();
    assert_eq!(sent.request.capability, "lean4:l1");
    assert!(!sent.allow_sorry);
    assert_eq!(
        sent.signatures,
        ["theorem goal : ¬ (∀ n : Nat, n + 1 ≤ 2 * n)"]
    );
    assert_eq!(sent.request.delivery_id, id);
    assert!(!sent.source.contains("xxxxxxxxxx"));
    assert!(sent.source.contains("exact Nat.not_succ_le_zero 0 (h 0)"));
    let service = r.mcp_service();
    let bob = prover_session("Bob", "1");
    let ada = prover_session("Ada", "1");
    assert!(
        assert_tool_error_text(&evidence(&r, &ada, &job).await).contains("no verified refutation")
    );
    assert!(service
        .get_verification_job_http(&bob, id, T0 + 2.0)
        .await
        .is_err());
    assert_eq!(r.api.poll_calls.load(Ordering::SeqCst), 0);
    r.api.set_completed("passed", true, None);
    let (done, concurrent) = tokio::join!(poll(&r, &job), poll(&r, &job));
    assert_eq!(done, concurrent);
    assert_eq!(done["pending"], false);
    let result = &done["result"];
    assert_eq!(result["verified"], false);
    assert_eq!(result["trusted"], true);
    assert_eq!(result["ok"], true);
    assert_eq!(result["refutation"]["assessment"], "confirmed");
    assert_eq!(result["refutation"]["node_version"], 1);
    assert_eq!(
        result["refutation"]["content_sha256"],
        sent.request.content_sha256
    );
    assert!(!result.to_string().contains("not_succ_le_zero"));
    let admin = McpSession::from_auth(AuthContext {
        member_id: Some("Maintainer".into()),
        roles: BTreeSet::from(["admin".into()]),
        primary_role: Some("admin".into()),
        ..Default::default()
    });
    assert_eq!(
        service
            .get_verification_job_http(&admin, id, T0 + 5.0)
            .await
            .unwrap(),
        done
    );
    assert_eq!(submit(&r, args.clone()).await, done);
    assert!(done.get("refutation_source").is_none());
    let before = r.api.poll_calls.load(Ordering::SeqCst);
    assert_source(&evidence(&r, &admin, &job).await, &done, &sent.source);
    assert_source(&evidence(&r, &ada, &job).await, &done, &sent.source);
    let mut other_instance = ada.clone();
    other_instance.instance_session = Some("different".into());
    for caller in [&bob, &other_instance] {
        let denied = evidence(&r, caller, &job).await;
        assert_eq!(denied["error"]["code"], -32003, "{denied}");
        assert!(!denied.to_string().contains("lean_utf8_base64"));
    }
    assert_eq!(r.api.poll_calls.load(Ordering::SeqCst), before);
    let mut key = args;
    let obj = key.as_object_mut().unwrap();
    obj.remove("mode");
    obj.remove("proof_body");
    key["operation"] = json!("verify_refutation");
    let lookup = assert_tool_ok_json(
        &mcp_call_tool(
            &service,
            &prover_session("Ada", "1"),
            "get_verification_job",
            key.clone(),
            T0 + 6.0,
        )
        .await,
    );
    assert_eq!(lookup["status"], "succeeded");
    assert_eq!(lookup["job_id"], id);
    assert_eq!(lookup["result"]["refutation"], result["refutation"]);
    assert!(!lookup.to_string().contains("not_succ_le_zero"));
    assert!(lookup.get("refutation_source").is_none());
    key["include_refutation_source"] = json!(true);
    let denied = mcp_call_tool(&service, &ada, "get_verification_job", key, T0 + 7.0).await;
    assert!(assert_tool_error_text(&denied).contains("job_id"));
    assert_eq!(r.api.enqueue_count(), 1);
    assert_eq!(r.verify_attempts_used("n").await, 1);
    let intact: bool = sqlx::query_scalar(
        "SELECT n.status = 'LEASED' AND n.verified_body IS NULL AND n.dispatch_paused = 0
                AND n.version = 1 AND s.outcome = 'ACTIVE' AND s.ended_at IS NULL
                AND NOT EXISTS (SELECT 1 FROM verifications WHERE node_id = n.node_id)
                AND NOT EXISTS (SELECT 1 FROM submission_receipts WHERE node_id = n.node_id)
         FROM nodes n JOIN contribution_sessions s USING (node_id, lease_epoch)
         WHERE n.node_id = 'n'",
    )
    .fetch_one(r.pool.pool())
    .await
    .unwrap();
    assert!(intact);
    sqlx::query("UPDATE nodes SET statement = 'True', version = 2 WHERE node_id = 'n'")
        .execute(r.pool.pool())
        .await
        .unwrap();
    assert_source(&evidence(&r, &admin, &job).await, &done, &sent.source);
    // A later edit to a stored payload cannot substitute evidence for the signed bytes.
    sqlx::query(r#"UPDATE external_verification_jobs SET payload_json = '{"lean_source":"tampered"}' WHERE job_id = $1"#)
        .bind(id).execute(r.pool.pool()).await.unwrap();
    assert!(assert_tool_error_text(&evidence(&r, &admin, &job).await)
        .contains("no verified refutation"));
    assert_eq!(poll(&r, &job).await, done);
    r.finish().await;
}

#[tokio::test]
async fn refutation_rejects_source_mismatch_before_settling_even_with_a_trusted_pass() {
    let Some(r) = rig().await else { return };
    let job = submit(&r, setup(&r).await).await;
    sqlx::query(
        "UPDATE external_verification_jobs SET payload_json = jsonb_set(
                  payload_json::jsonb, '{lean_source}', to_jsonb('different'::text))::text
                  WHERE job_id = $1",
    )
    .bind(job["job_id"].as_str().unwrap())
    .execute(r.pool.pool())
    .await
    .unwrap();
    r.api.set_completed("passed", true, None);
    let done = poll(&r, &job).await;
    assert_eq!(done["result"]["ok"], false);
    assert!(done["result"]["refutation"].is_null());
    assert!(
        assert_tool_error_text(&evidence(&r, &prover_session("Ada", "1"), &job).await)
            .contains("no verified refutation")
    );
    r.finish().await;
}

#[tokio::test]
async fn refutation_http_shares_the_mcp_key_and_requires_the_full_frozen_context() {
    let Some(r) = rig().await else { return };
    let args = setup(&r).await;
    let ada = prover_session("Ada", "1");
    let mut http = args.clone();
    http.as_object_mut().unwrap().remove("mode");
    http["operation"] = json!("verify_refutation");
    let offline = McpService::new(r.repo.clone(), McpConfig::default());
    assert!(matches!(
        offline
            .enqueue_verification_job_http(&ada, &http, T0 + 1.0)
            .await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    let service = r.mcp_service();
    sqlx::query(r#"UPDATE nodes SET depends_on = '["missing"]' WHERE node_id = 'n'"#)
        .execute(r.pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        service
            .enqueue_verification_job_http(&ada, &http, T0 + 1.0)
            .await,
        Err(DomainError::Conflict(_))
    ));
    assert_eq!(r.api.enqueue_count(), 0);
    assert_eq!(r.verify_attempts_used("n").await, 0);
    sqlx::query("UPDATE nodes SET depends_on = '[]' WHERE node_id = 'n'")
        .execute(r.pool.pool())
        .await
        .unwrap();
    let queued = service
        .enqueue_verification_job_http(&ada, &http, T0 + 1.0)
        .await
        .unwrap();
    assert_eq!(submit(&r, args).await["job_id"], queued["job_id"]);
    http["proof_body"] = json!("by intro h; exact Nat.not_succ_le_zero 0 (h 0)");
    assert!(matches!(
        service
            .enqueue_verification_job_http(&ada, &http, T0 + 2.0)
            .await,
        Err(DomainError::Conflict(_))
    ));
    assert_eq!(r.api.enqueue_count(), 1);
    r.finish().await;
}

#[tokio::test]
async fn refutation_pins_version_and_hypotheses_even_if_a_positive_proof_wins() {
    for (case, expected) in [
        ("revision", "stale"),
        ("prior", "conditional"),
        ("prior_changed", "stale"),
        ("proof", "conflict"),
    ] {
        let Some(r) = rig().await else { return };
        let args = setup(&r).await;
        if case.starts_with("prior") {
            r.open_node("t", "d").await;
            sqlx::query(r#"UPDATE nodes SET depends_on = '["d"]' WHERE node_id = 'n'"#)
                .execute(r.pool.pool())
                .await
                .unwrap();
        }
        let job = submit(&r, args.clone()).await;
        let update = match case {
            "revision" => "UPDATE nodes SET statement = '∀ n : Nat, 1 ≤ n → n + 1 ≤ 2 * n', version = 2 WHERE node_id = 'n'",
            "prior_changed" => "UPDATE nodes SET statement = '1 = 1' WHERE node_id = 'd'",
            "proof" => "UPDATE nodes SET status = 'VERIFIED', verified_body = 'retained' WHERE node_id = 'n'",
            _ => "SELECT 1",
        };
        sqlx::query(update).execute(r.pool.pool()).await.unwrap();
        r.api.set_completed("passed", true, None);
        let done = poll(&r, &job).await;
        let record = &done["result"]["refutation"];
        assert_eq!(record["assessment"], expected, "{case}");
        assert_eq!(record["manual_review_required"], true);
        assert_eq!(record["node_version"], 1);
        if case.starts_with("prior") {
            assert_eq!(record["scope"]["dependency_ids"], json!(["d"]));
        }
        if case == "proof" {
            let body: String =
                sqlx::query_scalar("SELECT verified_body FROM nodes WHERE node_id = 'n'")
                    .fetch_one(r.pool.pool())
                    .await
                    .unwrap();
            assert_eq!(body, "retained");
        }
        assert_eq!(submit(&r, args).await, done);
        let sent = r.api.enqueued.lock().unwrap()[0].clone();
        let reply = evidence(&r, &prover_session("Ada", "1"), &job).await;
        assert_source(&reply, &done, &sent.source);
        r.finish().await;
    }
}

#[tokio::test]
async fn refutation_rejects_overrides_and_never_accepts_unsigned_or_untrusted_results() {
    let Some(r) = rig().await else { return };
    let mut args = setup(&r).await;
    let ada = prover_session("Ada", "1");
    let service = r.mcp_service();
    for (field, value) in [
        ("statement", json!("False")),
        ("helpers", json!("")),
        ("imports", json!([])),
        ("proof_body", json!("by sorry")),
        ("proof_body", json!("1")),
        ("lease_epoch", json!(0)),
        ("submission_id", Value::Null),
        ("tokens_used", json!(1)),
    ] {
        let mut bad = args.clone();
        bad[field] = value;
        let reply = mcp_call_tool(&service, &ada, "submit_proof", bad, T0 + 1.0).await;
        assert!(
            reply["result"]["isError"] == true || reply["error"].is_object(),
            "{field}: {reply}"
        );
    }
    assert_eq!(r.api.enqueue_count(), 0);
    sqlx::query("UPDATE nodes SET max_verify_attempts = 1 WHERE node_id = 'n'")
        .execute(r.pool.pool())
        .await
        .unwrap();
    for (i, kind) in ["unsigned", "untrusted", "timeout", "failed"]
        .iter()
        .enumerate()
    {
        args["submission_id"] = json!(format!("negative-{i}"));
        let job = submit(&r, args.clone()).await;
        assert_eq!(r.verify_attempts_used("n").await, 1);
        match *kind {
            "unsigned" => r.api.set_draft_completed("passed", None, "draft"),
            "untrusted" => {
                *r.api.poll_result.lock().unwrap() = TrustedJobStatus::Completed {
                    outcome: "passed".into(),
                    trusted: false,
                    verified: true,
                    failure_class: None,
                    receipt_json: json!({}),
                }
            }
            "timeout" => r.api.set_completed("infra_fault", false, Some("timeout")),
            _ => r.api.set_completed("failed", false, Some("proof_rejected")),
        }
        let done = poll(&r, &job).await;
        assert_eq!(done["result"]["ok"], false);
        assert_eq!(done["result"]["verified"], false);
        assert!(done["result"]["refutation"].is_null());
        assert!(assert_tool_error_text(&evidence(&r, &ada, &job).await)
            .contains("no verified refutation"));
        assert_eq!(
            r.verify_attempts_used("n").await,
            i32::from(*kind == "failed")
        );
    }
    args["submission_id"] = json!("over-quota");
    let denied = mcp_call_tool(&service, &ada, "submit_proof", args, T0 + 4.0).await;
    assert!(assert_tool_error_text(&denied).contains("max_verify_attempts"));
    assert_eq!(r.api.enqueue_count(), 4);
    r.finish().await;
}
