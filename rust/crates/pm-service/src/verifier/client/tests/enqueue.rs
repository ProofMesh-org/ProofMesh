use super::*;

#[tokio::test]
async fn http_client_roundtrip_unified_trusted_and_draft_endpoints() {
    let req = sample_request();
    let mut draft_req = sample_request();
    draft_req.request_id = "pmjob-draft0000000000000000000000000001".into();
    draft_req.capability = "lean4:l1-draft".into();
    let receipt_key = "receipt-secret-0123456789abcdef01234";
    let submit_token = "submit-secret-0123456789abcdef012345";

    let mut receipt = serde_json::to_value(&req).unwrap();
    receipt.as_object_mut().unwrap().extend(
        json!({
            "lease_id": "lease-0000000000000001",
            "worker_id": "draft-402247418ddd",
            "epoch": 1,
            "attempt": 1,
            "outcome": "passed",
            "trusted": true
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    let signed_status_body = sign_view(&req, &receipt, receipt_key).to_string();

    let (trusted_url, trusted_reqs, trusted_handle) = spawn_scripted_http_server(vec![
        (
            200,
            json!({"status": "enqueued", "request_id": req.request_id}).to_string(),
        ),
        (200, signed_status_body),
        // Lost enqueue acknowledgement, then a bound queue status.
        (502, String::new()),
        (200, json!({"request": req, "state":"queued"}).to_string()),
        // An acknowledgement for another ID cannot stand in for this job.
        (
            200,
            json!({"status":"replayed", "request_id":"unrelated"}).to_string(),
        ),
        (404, String::new()),
        // Unified draft submission and polling over the same /v1/enqueue-lean + /v1/status.
        (
            200,
            json!({"status": "enqueued", "request_id": draft_req.request_id}).to_string(),
        ),
        (
            200,
            json!({"state": "queued", "request": draft_req, "attempts": 0, "signed": null})
                .to_string(),
        ),
        (
            200,
            json!({
                "state": "completed",
                "request": draft_req,
                "attempts": 1,
                "signed": null,
                "draft_result": {
                    "outcome": "failed",
                    "failure_class": "proof_rejected",
                    "detail": "line 3: unknown tactic",
                    "worker_id": "draft-112233445566",
                    "trusted": false
                }
            })
            .to_string(),
        ),
    ]);

    let client = HttpExternalVerifier::new(ExternalVerifierConfig {
        trusted: Some(TrustedVerifierConfig {
            url: trusted_url,
            submit_token: submit_token.into(),
            receipt_key: receipt_key.into(),
            fallback_receipt_keys: vec![],
            worker_id: "*".into(),
            capability: "lean4:l1".into(),
            environment_id: "lean436".into(),
            required_modules: BTreeSet::from(["Mathlib".into()]),
            same_host_plans: None,
        }),
        reconcile_interval: Duration::from_secs(1),
    })
    .unwrap();

    let payload = VerifierLeanPayload {
        request: req.clone(),
        source: "import Mathlib\ntheorem demo : 2 + 2 = 4 := by decide\n".into(),
        signatures: vec!["theorem demo : 2 + 2 = 4".into()],
        allowed_imports: BTreeSet::from(["Mathlib".to_owned()]),
        target_module: None,
        allow_sorry: false,
        submitter_member_id: Some("Ada".into()),
    };
    let enqueue_status = client.enqueue_trusted_lean(&payload).await.unwrap();
    assert_eq!(enqueue_status, "enqueued");

    let trusted_status = client.poll_trusted_status(&req).await.unwrap();
    assert!(matches!(
        trusted_status,
        TrustedJobStatus::Completed {
            verified: true,
            trusted: true,
            ..
        }
    ));

    assert_eq!(
        client.enqueue_trusted_lean(&payload).await.unwrap(),
        "enqueued"
    );
    assert!(matches!(
        client.enqueue_trusted_lean(&payload).await,
        Err(DomainError::ServiceUnavailable(_))
    ));

    let draft_payload = VerifierLeanPayload {
        request: draft_req.clone(),
        source: "theorem demo : 2 + 2 = 4 := by sorry\n".into(),
        signatures: vec!["theorem demo : 2 + 2 = 4".into()],
        allowed_imports: BTreeSet::from(["Mathlib".to_owned()]),
        target_module: None,
        allow_sorry: true,
        submitter_member_id: Some("Ada".into()),
    };
    assert_eq!(
        client.enqueue_trusted_lean(&draft_payload).await.unwrap(),
        "enqueued"
    );
    assert_eq!(
        client.poll_trusted_status(&draft_req).await.unwrap(),
        TrustedJobStatus::Pending {
            state: "queued".into()
        }
    );
    assert_eq!(
        client.poll_trusted_status(&draft_req).await.unwrap(),
        TrustedJobStatus::DraftCompleted {
            outcome: "failed".into(),
            failure_class: Some("proof_rejected".into()),
            detail: Some("line 3: unknown tactic".into()),
            worker_id: Some("draft-112233445566".into()),
            peak_rss_mb: None,
        }
    );

    trusted_handle.join().unwrap();

    let t_reqs = trusted_reqs.lock().unwrap();
    assert_eq!(t_reqs.len(), 9);
    assert_eq!(t_reqs[0].method, "POST");
    assert_eq!(t_reqs[0].path, "/v1/enqueue-lean");
    assert_eq!(
        t_reqs[0].auth.as_deref(),
        Some(&format!("Bearer {submit_token}") as &str)
    );
    let sent_payload: Value = serde_json::from_str(&t_reqs[0].body).unwrap();
    assert_eq!(sent_payload["request"]["request_id"], req.request_id);
    assert_eq!(sent_payload["submitter_member_id"], "Ada");
    assert!(sent_payload.get("allow_sorry").is_none());
    assert_eq!(sent_payload["required_modules"], json!(["Mathlib"]));
    let sent_draft: Value = serde_json::from_str(&t_reqs[6].body).unwrap();
    assert_eq!(sent_draft["request"]["capability"], "lean4:l1-draft");
    assert_eq!(sent_draft["allow_sorry"], true);
    assert!(sent_draft.get("required_modules").is_none());
}

#[test]
fn required_modules_are_bound_to_allowed_canonical_header_and_trusted_lane() {
    let cfg = TrustedVerifierConfig {
        url: "http://127.0.0.1:8791".into(),
        submit_token: "test".into(),
        receipt_key: "test".into(),
        fallback_receipt_keys: vec![],
        worker_id: "worker".into(),
        capability: "lean4:l1".into(),
        environment_id: "lean436".into(),
        required_modules: BTreeSet::from([
            "Lib.A".into(),
            "Lib.B".into(),
            "Lib.C".into(),
            "Lib.D".into(),
        ]),
        same_host_plans: None,
    };
    let mut payload = VerifierLeanPayload {
        request: sample_request(),
        source: "import Lib.A\nimport Lib.B\n-- import Lib.C\ntheorem t : True := by trivial\nimport Lib.D\n".into(),
        signatures: vec![],
        allowed_imports: BTreeSet::from(["Lib.A".into(), "Lib.C".into(), "Lib.D".into()]),
        target_module: None,
        allow_sorry: false,
        submitter_member_id: None,
    };
    let body = lean_enqueue_body(&cfg, &payload).unwrap();
    assert_eq!(body["required_modules"], json!(["Lib.A"]));
    payload.request.environment_id = "other".into();
    assert!(lean_enqueue_body(&cfg, &payload).is_err());
    payload.request.capability = "lean4:l1-draft".into();
    payload.allow_sorry = true;
    assert!(lean_enqueue_body(&cfg, &payload)
        .unwrap()
        .get("required_modules")
        .is_none());
    payload.request.capability = "lean4:l1-glue".into();
    assert!(lean_enqueue_body(&cfg, &payload)
        .unwrap()
        .get("required_modules")
        .is_none());
    payload.request.capability = "lean4:l1".into();
    payload.request.environment_id = cfg.environment_id.clone();
    payload.source = "-- comment\nimport Lib.A\n".into();
    assert!(lean_enqueue_body(&cfg, &payload)
        .unwrap()
        .get("required_modules")
        .is_none());
    let mut disabled = cfg.clone();
    disabled.required_modules.clear();
    assert_eq!(
        lean_enqueue_body(&disabled, &payload).unwrap(),
        serde_json::to_value(&payload).unwrap()
    );
}

#[test]
fn replan_preflight_measures_configured_wire_body_and_local_plan() {
    let dir = std::env::temp_dir().join(format!("pm-replan-preflight-{}", std::process::id()));
    let local = SameHostPlanConfig {
        plans_dir: dir.clone(),
        lean: dir.join("lean"),
        lake: None,
        directory: dir.clone(),
        revision: "1".repeat(40),
        toolchain: "toolchain".into(),
        manifest_sha256: "2".repeat(64),
        timeout_secs: 60,
        memory_mb: 1024,
    };
    for same_host in [false, true] {
        let cfg = TrustedVerifierConfig {
            url: "http://127.0.0.1:8791".into(),
            submit_token: "test".into(),
            receipt_key: "test".into(),
            fallback_receipt_keys: vec![],
            worker_id: "worker".into(),
            capability: "lean4:l1".into(),
            environment_id: "lean436".into(),
            required_modules: if same_host {
                BTreeSet::new()
            } else {
                BTreeSet::from(["Lib.A".into()])
            },
            same_host_plans: same_host.then(|| local.clone()),
        };
        let mut payload = VerifierLeanPayload {
            request: sample_request(),
            source: "import Lib.A\n".into(),
            signatures: vec!["theorem goal : True".into()],
            allowed_imports: BTreeSet::from(["Lib.A".into()]),
            target_module: None,
            allow_sorry: false,
            submitter_member_id: Some("Author".into()),
        };
        let (limit, overhead) = if same_host {
            (
                MAX_SAME_HOST_PLAN_BYTES,
                plans::encode_same_host_lean_plan(&local, &payload)
                    .unwrap()
                    .len(),
            )
        } else {
            (
                MAX_LEAN_PAYLOAD_BYTES,
                lean_enqueue_body(&cfg, &payload).unwrap().to_string().len(),
            )
        };
        let client = HttpExternalVerifier::new(ExternalVerifierConfig {
            trusted: Some(cfg),
            reconcile_interval: Duration::from_secs(1),
        })
        .unwrap();
        let remaining = limit - overhead;
        payload.source.push_str(&"\\".repeat(remaining / 2));
        if remaining % 2 == 1 {
            payload.source.push('x');
        }
        client.preflight_replan_payload(&payload).unwrap();
        payload.source.push('x');
        let err = client.preflight_replan_payload(&payload).unwrap_err();
        assert!(
            matches!(err, DomainError::BadRequest(msg) if msg.contains(&(limit + 1).to_string())
            && msg.contains(&limit.to_string()) && !msg.contains("pm-replan-preflight"))
        );
    }
    assert!(!dir.exists());
}
