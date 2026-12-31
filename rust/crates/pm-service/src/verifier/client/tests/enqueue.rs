use super::*;

#[tokio::test]
async fn router_terminal_uses_a_separate_token_and_requires_a_matching_ack() {
    let mut request = sample_request();
    request.capability = "lean4:l1-draft".into();
    let (url, recorded, handle) = spawn_scripted_http_server(vec![
        (
            200,
            json!({"ok": true, "request_id": "unrelated"}).to_string(),
        ),
        (
            200,
            json!({"ok": true, "request_id": request.request_id}).to_string(),
        ),
    ]);
    let config = ExternalVerifierConfig {
        trusted: Some(TrustedVerifierConfig {
            url,
            submit_token: "local-submit".into(),
            receipt_key: "local-receipt".into(),
            fallback_receipt_keys: vec![],
            pmev_receipt_keys: vec![],
            worker_id: "worker".into(),
            capability: "lean4:l1".into(),
            environment_id: "lean436".into(),
            required_modules: BTreeSet::new(),
            same_host_plans: None,
        }),
        reconcile_interval: Duration::from_secs(1),
    };
    let client = HttpExternalVerifier::new(config.clone()).unwrap();
    assert!(!client.router_notifications());
    assert!(client
        .with_router_terminal_token(Some("local-submit".into()))
        .is_err());
    let client = HttpExternalVerifier::new(config)
        .unwrap()
        .with_router_terminal_token(Some("local-confirm".into()))
        .unwrap();
    assert!(client
        .record_router_terminal(&request, "passed", true, true)
        .await
        .is_err());
    client
        .record_router_terminal(&request, "passed", true, true)
        .await
        .unwrap();
    handle.join().unwrap();
    let records = recorded.lock().unwrap();
    assert_eq!(records.len(), 2);
    for record in records.iter() {
        assert_eq!(record.path, "/v1/record_terminal");
        assert_eq!(record.auth.as_deref(), Some("Bearer local-confirm"));
        let expected = json!({"request": request, "request_id":request.request_id, "status":"passed", "late":true, "refunded":true});
        assert_eq!(
            serde_json::from_str::<Value>(&record.body).unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn resumable_primary_is_explicit_and_never_inferred_from_replan_id() {
    let mut request = sample_request();
    request.request_id = format!("pmreplan-{}-0", "a".repeat(64));
    request.delivery_id.clone_from(&request.request_id);
    let mut payload = VerifierLeanPayload {
        request,
        source: "theorem demo : True := trivial\n".into(),
        signatures: vec!["theorem demo : True".into()],
        allowed_imports: BTreeSet::new(),
        target_module: None,
        allow_sorry: false,
        submitter_member_id: None,
    };
    let ack = json!({"status":"enqueued","request_id":payload.request.request_id}).to_string();
    let (url, recorded, handle) = spawn_scripted_http_server(vec![
        (200, ack.clone()),
        (200, ack.clone()),
        (404, String::new()),
        (200, ack),
    ]);
    let mut cfg = TrustedVerifierConfig {
        url,
        submit_token: "local-test-submit".into(),
        receipt_key: "local-test-key".into(),
        fallback_receipt_keys: vec![],
        pmev_receipt_keys: vec![],
        worker_id: "worker".into(),
        capability: "lean4:l1".into(),
        environment_id: "lean436".into(),
        required_modules: BTreeSet::new(),
        same_host_plans: None,
    };
    let client = |cfg| {
        HttpExternalVerifier::new(ExternalVerifierConfig {
            trusted: Some(cfg),
            reconcile_interval: Duration::from_secs(1),
        })
        .unwrap()
    };
    let remote = client(cfg.clone());
    remote.enqueue_trusted_lean(&payload).await.unwrap();
    remote
        .enqueue_resumable_primary_lean(&payload)
        .await
        .unwrap();
    assert!(matches!(
        remote.probe_trusted_status(&payload.request).await,
        Err(DomainError::NotFound(_))
    ));

    let dir = std::env::temp_dir().join(format!("pm-resume-primary-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    cfg.same_host_plans = Some(SameHostPlanConfig {
        plans_dir: dir.clone(),
        lean: dir.join("lean"),
        lake: None,
        directory: dir.join("project"),
        revision: "1".repeat(40),
        toolchain: "leanprover/lean4:v4.36.0".into(),
        manifest_sha256: "2".repeat(64),
        timeout_secs: 60,
        memory_mb: 1024,
    });
    let local = client(cfg);
    local
        .enqueue_resumable_primary_lean(&payload)
        .await
        .unwrap();
    std::fs::remove_file(same_host_plan_path(&dir, &payload.request.request_id)).unwrap();
    std::fs::remove_dir(dir).unwrap();
    payload.request.capability = "lean4:l1-draft".into();
    assert!(matches!(
        local.enqueue_resumable_primary_lean(&payload).await,
        Err(DomainError::BadRequest(_))
    ));
    handle.join().unwrap();
    let requests = recorded.lock().unwrap();
    let observed: Vec<_> = requests
        .iter()
        .map(|r| (r.path.as_str(), r.verifier_resume.as_deref()))
        .collect();
    assert_eq!(
        observed,
        [
            ("/v1/enqueue-lean", None),
            ("/v1/enqueue-lean", Some("primary")),
            ("/v1/status", None),
            ("/v1/enqueue", Some("primary")),
        ]
    );
}

#[tokio::test]
async fn only_bound_negative_acknowledgements_allow_draft_cancellation() {
    let mut req = sample_request();
    req.capability = "lean4:l1-draft".into();
    let primary =
        json!({"error":"upstream_unavailable","uncommitted":true,"request_id":req.request_id});
    let (url, recorded, handle) = spawn_scripted_http_server(vec![
        (503, primary.to_string()),
        (503, json!({"error":"busy"}).to_string()),
        (404, String::new()),
        (503, json!({"error":"pmev_grayscale_unavailable","detail":"[uncommitted] unrelated","request_id":"other","uncommitted":true}).to_string()),
        (503, json!({"error":"upstream_unavailable","uncommitted":true}).to_string()),
        (502, String::new()),
        (503, primary.to_string()),
        (429, json!({"error":"draft_queue_capacity_exceeded"}).to_string()),
        (429, json!({"error":"busy"}).to_string()),
    ]);
    let client = HttpExternalVerifier::new(ExternalVerifierConfig {
        trusted: Some(TrustedVerifierConfig {
            url,
            submit_token: "local-test-submit".into(),
            receipt_key: "local-test-key".into(),
            fallback_receipt_keys: vec![],
            pmev_receipt_keys: vec![],
            worker_id: "worker".into(),
            capability: "lean4:l1".into(),
            environment_id: "lean436".into(),
            required_modules: BTreeSet::new(),
            same_host_plans: None,
        }),
        reconcile_interval: Duration::from_secs(1),
    })
    .unwrap();
    for (route, unsent) in [
        (Route::Default, true),
        (Route::Pmev, false),
        (Route::Pmev, false),
        (Route::Default, true),
        (Route::Default, true),
        (Route::Default, false),
    ] {
        let err = client
            .post_enqueue_with_options("enqueue-lean", &req, &json!({"request":req}), route)
            .await
            .unwrap_err();
        assert_eq!(is_confirmed_unsent(&err), unsent, "{err:?}");
        if route == Route::Pmev {
            assert!(pm_domain::is_pmev_unavailable(&err), "{err:?}");
        }
    }
    handle.join().unwrap();
    let requests = recorded.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.path == "/v1/enqueue-lean")
            .count(),
        6
    );
    assert_eq!(
        requests.iter().filter(|r| r.path == "/v1/status").count(),
        3
    );
}

#[tokio::test]
async fn formal_pilot_http_rejections_need_bound_status_before_resolving_delivery() {
    let mut payload = VerifierLeanPayload {
        request: sample_request(),
        source: "theorem demo : True := trivial\n".into(),
        signatures: vec!["theorem demo : True".into()],
        allowed_imports: BTreeSet::new(),
        target_module: None,
        allow_sorry: false,
        submitter_member_id: Some("Ada".into()),
    };
    payload.request.request_id = format!("pmformal-{}", "a".repeat(64));
    let unsent = json!({
        "error": "pmev_grayscale_unavailable",
        "request_id": payload.request.request_id,
        "uncommitted": true,
    })
    .to_string();
    let mut unrelated = payload.request.clone();
    unrelated.work_version += 1;
    let queued = |request: &VerifierRequestEnvelope| {
        json!({"request": request, "state":"queued"}).to_string()
    };
    let (url, recorded, handle) = spawn_scripted_http_server(vec![
        (400, String::new()),
        (404, String::new()),
        (413, "proxy rejected body".into()),
        (404, String::new()),
        (422, String::new()),
        (404, String::new()),
        // A negative acknowledgement is only authoritative on the protocol's 503.
        (400, unsent.clone()),
        (200, queued(&unrelated)),
        (413, String::new()),
        (200, queued(&payload.request)),
        (422, String::new()),
        (503, unsent.clone()),
        (503, unsent),
        // Neither an ordinary primary request nor a non-pilot PMEV request probes.
        (400, String::new()),
        (413, String::new()),
    ]);
    let client = HttpExternalVerifier::new(ExternalVerifierConfig {
        trusted: Some(TrustedVerifierConfig {
            url,
            submit_token: "local-test-submit".into(),
            receipt_key: "local-test-key".into(),
            fallback_receipt_keys: vec![],
            pmev_receipt_keys: vec![],
            worker_id: "worker".into(),
            capability: "lean4:l1".into(),
            environment_id: "lean436".into(),
            required_modules: BTreeSet::new(),
            same_host_plans: None,
        }),
        reconcile_interval: Duration::from_secs(1),
    })
    .unwrap();
    for status in [400, 413, 422, 400] {
        let err = client.enqueue_pmev_lean(&payload).await.unwrap_err();
        assert!(pm_domain::is_pmev_unavailable(&err), "{err:?}");
        assert!(!is_confirmed_unsent(&err), "{err:?}");
        assert!(err.to_string().contains(&format!("HTTP {status}")));
        assert!(!err.to_string().contains("proxy rejected body"));
    }
    assert_eq!(
        client.enqueue_pmev_lean(&payload).await.unwrap(),
        "enqueued"
    );
    for _ in 0..2 {
        let err = client.enqueue_pmev_lean(&payload).await.unwrap_err();
        assert!(is_confirmed_unsent(&err), "{err:?}");
    }
    assert!(matches!(
        client.enqueue_trusted_lean(&payload).await,
        Err(DomainError::BadRequest(_))
    ));
    let lookup = json!({"request_id": payload.request.request_id});
    payload.request = sample_request();
    assert!(matches!(
        client.enqueue_pmev_lean(&payload).await,
        Err(DomainError::BadRequest(_))
    ));
    assert_eq!(recorded.lock().unwrap().len(), 15);
    handle.join().unwrap();
    let requests = recorded.lock().unwrap();
    for [send, status] in requests[..12].as_chunks::<2>().0 {
        assert_eq!(send.path, "/v1/enqueue-lean");
        assert_eq!(send.verifier_channel.as_deref(), Some("pmev"));
        assert_eq!(status.path, "/v1/status");
        assert_eq!(serde_json::from_str::<Value>(&status.body).unwrap(), lookup);
    }
    assert_eq!(requests[12].verifier_channel.as_deref(), Some("pmev"));
    assert_eq!(requests[13].verifier_channel, None);
    assert_eq!(requests[14].verifier_channel.as_deref(), Some("pmev"));
}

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
            pmev_receipt_keys: vec![],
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
        pmev_receipt_keys: vec![],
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
            pmev_receipt_keys: vec![],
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

#[tokio::test]
async fn pmev_lean_and_dag_enqueue_send_grayscale_header_and_verify_pmev_key_status() {
    let submit_token = "submit-secret-0123456789abcdef012345";
    let primary_key = "primary-receipt-secret-0123456789abc";
    let pmev_dag_key = "pmev-dag-receipt-secret-0123456789ab";

    let lean_req = sample_request();
    let manifest_json = r#"{"schema_version":1,"root":"PmSeal.Anchor","modules":[]}"#.to_string();
    let manifest_sha = hex::encode(Sha256::digest(manifest_json.as_bytes()));
    let mut dag_req = sample_request();
    dag_req.request_id = "pmjob-dag0123456789abcdef0123456789".into();
    dag_req.capability = "lean4:dag-l2".into();
    dag_req.content_sha256 = manifest_sha;

    let dag_receipt = json!({
        "schema_version": dag_req.schema_version,
        "request_id": dag_req.request_id,
        "project_id": dag_req.project_id,
        "bench_id": dag_req.bench_id,
        "manifest_version": dag_req.manifest_version,
        "work_id": dag_req.work_id,
        "work_version": dag_req.work_version,
        "delivery_id": dag_req.delivery_id,
        "capability": dag_req.capability,
        "environment_id": dag_req.environment_id,
        "content_sha256": dag_req.content_sha256,
        "worker_id": "pmev-dag-center",
        "lease_id": "lease-0000000000000007",
        "epoch": 1,
        "attempt": 1,
        "outcome": "passed",
        "failure_class": Value::Null,
        "trusted": true,
    });
    let signed_dag_status = sign_view(&dag_req, &dag_receipt, pmev_dag_key).to_string();

    let (url, recorded, handle) = spawn_scripted_http_server(vec![
        (
            200,
            json!({"status": "enqueued", "request_id": lean_req.request_id}).to_string(),
        ),
        (
            200,
            json!({"status": "enqueued", "request_id": dag_req.request_id}).to_string(),
        ),
        (200, signed_dag_status),
    ]);

    let client = HttpExternalVerifier::new(ExternalVerifierConfig {
        trusted: Some(TrustedVerifierConfig {
            url,
            submit_token: submit_token.into(),
            receipt_key: primary_key.into(),
            fallback_receipt_keys: vec![],
            pmev_receipt_keys: vec![pmev_dag_key.into()],
            worker_id: "primary-pinned-worker".into(),
            capability: "lean4:l1".into(),
            environment_id: "lean436".into(),
            required_modules: BTreeSet::new(),
            same_host_plans: None,
        }),
        reconcile_interval: Duration::from_secs(1),
    })
    .unwrap();

    // 6 MiB single-file source exceeds default 2.5 MiB JSON limit, but succeeds on `enqueue_pmev_lean` (12 MiB).
    let six_mib_source = format!(
        "import Mathlib\n-- {}\ntheorem demo : True := trivial\n",
        "x".repeat(6 * 1024 * 1024)
    );
    let pmev_lean = VerifierLeanPayload {
        request: lean_req,
        source: six_mib_source,
        signatures: vec!["theorem demo : True".into()],
        allowed_imports: BTreeSet::from(["Mathlib".to_owned()]),
        target_module: None,
        allow_sorry: false,
        submitter_member_id: Some("Ada".into()),
    };
    assert_eq!(
        client.enqueue_pmev_lean(&pmev_lean).await.unwrap(),
        "enqueued"
    );

    let dag_payload = VerifierDagPayload {
        request: dag_req.clone(),
        manifest: manifest_json,
        sources: std::collections::BTreeMap::new(),
        submitter_member_id: Some("Ada".into()),
    };
    assert_eq!(
        client.enqueue_trusted_dag(&dag_payload).await.unwrap(),
        "enqueued"
    );

    let polled = client.poll_trusted_status(&dag_req).await.unwrap();
    assert!(matches!(
        polled,
        TrustedJobStatus::Completed {
            verified: true,
            trusted: true,
            ..
        }
    ));

    handle.join().unwrap();
    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[0].path, "/v1/enqueue-lean");
    assert_eq!(reqs[0].verifier_channel.as_deref(), Some("pmev"));
    assert_eq!(reqs[1].path, "/v1/enqueue-dag");
    assert_eq!(reqs[1].verifier_channel.as_deref(), Some("pmev"));
    assert_eq!(reqs[2].path, "/v1/status");
}

#[tokio::test]
async fn f02_pmev_enqueue_preserves_503_unavailable_and_422_structured_codes_without_source_echo() {
    let manifest_json = r#"{"schema_version":1,"root":"PmSeal.Anchor","modules":[]}"#.to_string();
    let manifest_sha = hex::encode(Sha256::digest(manifest_json.as_bytes()));
    let mut dag_req = sample_request();
    dag_req.request_id = "pmjob-f02dag0123456789abcdef012345".into();
    dag_req.capability = "lean4:dag-l2".into();
    dag_req.content_sha256 = manifest_sha;
    let dag_payload = VerifierDagPayload {
        request: dag_req,
        manifest: manifest_json,
        sources: std::collections::BTreeMap::new(),
        submitter_member_id: Some("Bob".into()),
    };

    let (url, recorded, handle) = spawn_scripted_http_server(vec![
        // 1) Uncommitted 503 from `pmev_gray_router.py`: returns immediately without probing `/v1/status`.
        (
            503,
            json!({
                "error": "pmev_grayscale_unavailable",
                "detail": "beta_dag upstream unavailable",
                "request_id": dag_payload.request.request_id,
                "uncommitted": true
            })
            .to_string(),
        ),
        // 2) The remote write can finish after a transient 404.
        (
            503,
            json!({
                "error": "pmev_grayscale_unavailable",
                "detail": "beta_dag upstream timed out",
                "uncommitted": false
            })
            .to_string(),
        ),
        (404, json!({"error": "not_found"}).to_string()),
        // 3) Ambiguous 503 (`uncommitted: false`) followed by `/v1/status` 503 -> stays ambiguous!
        (
            503,
            json!({
                "error": "pmev_grayscale_unavailable",
                "detail": "beta_dag upstream timed out",
                "uncommitted": false
            })
            .to_string(),
        ),
        (
            503,
            json!({
                "error": "pmev_grayscale_unavailable",
                "detail": "beta_dag status unavailable",
                "uncommitted": false
            })
            .to_string(),
        ),
        // 4) 422 `definitions_budget_exceeded`.
        (
            422,
            json!({
                "error": "definitions_budget_exceeded",
                "detail": "definitions budget 2097200 exceeds 2097152"
            })
            .to_string(),
        ),
        // 5) 422 `manifest_rejected` with clean Mode-M diagnostic.
        (
            422,
            json!({
                "error": "manifest_rejected",
                "detail": "module GrayWork.Defs is outside Mode-M"
            })
            .to_string(),
        ),
        // 6) 422 `manifest_rejected` attempting to echo raw Lean code (`:=`) -> detail sanitized!
        (
            422,
            json!({
                "error": "manifest_rejected",
                "detail": "theorem Secret.code : True := trivial"
            })
            .to_string(),
        ),
    ]);

    let client = HttpExternalVerifier::new(ExternalVerifierConfig {
        trusted: Some(TrustedVerifierConfig {
            url,
            submit_token: "submit-secret-0123456789abcdef012345".into(),
            receipt_key: "primary-receipt-secret-0123456789abc".into(),
            fallback_receipt_keys: vec![],
            pmev_receipt_keys: vec![],
            worker_id: "primary-pinned-worker".into(),
            capability: "lean4:l1".into(),
            environment_id: "lean436".into(),
            required_modules: BTreeSet::new(),
            same_host_plans: None,
        }),
        reconcile_interval: Duration::from_secs(1),
    })
    .unwrap();

    // 1) Uncommitted 503
    let err1 = client.enqueue_trusted_dag(&dag_payload).await.unwrap_err();
    assert!(
        pm_domain::is_uncommitted_pmev_unavailable(&err1),
        "{err1:?}"
    );
    assert!(err1.to_string().contains("beta_dag upstream unavailable"));

    // 2) Ambiguous 503 + 404 status probe -> still ambiguous
    let err2 = client.enqueue_trusted_dag(&dag_payload).await.unwrap_err();
    assert!(pm_domain::is_pmev_unavailable(&err2), "{err2:?}");
    assert!(
        !pm_domain::is_uncommitted_pmev_unavailable(&err2),
        "{err2:?}"
    );

    // 3) Ambiguous 503 + 503 status probe -> remains ambiguous (`!uncommitted`)
    let err3 = client.enqueue_trusted_dag(&dag_payload).await.unwrap_err();
    assert!(pm_domain::is_pmev_unavailable(&err3), "{err3:?}");
    assert!(
        !pm_domain::is_uncommitted_pmev_unavailable(&err3),
        "{err3:?}"
    );

    // 4) 422 definitions_budget_exceeded
    let err4 = client.enqueue_trusted_dag(&dag_payload).await.unwrap_err();
    assert!(
        matches!(err4, DomainError::BadRequest(ref m) if m.starts_with("definitions_budget_exceeded:")),
        "{err4:?}"
    );

    // 5) 422 manifest_rejected (clean detail preserved)
    let err5 = client.enqueue_trusted_dag(&dag_payload).await.unwrap_err();
    assert!(
        matches!(err5, DomainError::BadRequest(ref m) if m == "manifest_rejected: module GrayWork.Defs is outside Mode-M"),
        "{err5:?}"
    );

    // 6) 422 manifest_rejected (raw code sanitized)
    let err6 = client.enqueue_trusted_dag(&dag_payload).await.unwrap_err();
    assert!(
        matches!(err6, DomainError::BadRequest(ref m) if m.starts_with("manifest_rejected:") && !m.contains("Secret.code") && !m.contains(":=")),
        "{err6:?}"
    );

    handle.join().unwrap();
    let reqs = recorded.lock().unwrap();
    assert_eq!(reqs.len(), 8);
}
