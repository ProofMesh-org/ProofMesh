#[tokio::test]
async fn http_client_same_host_plan_mode_writes_atomic_plan_and_calls_v1_enqueue() {
    let dir = std::env::temp_dir().join(format!(
        "pm-service-same-host-plan-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let req = sample_request();
    let submit_token = "submit-secret-0123456789abcdef012345";
    let (trusted_url, trusted_reqs, trusted_handle) = spawn_scripted_http_server(vec![
        (
            200,
            json!({"status": "enqueued", "request_id": req.request_id}).to_string(),
        ),
        (503, String::new()),
        (404, json!({"error": "unknown_request"}).to_string()),
        (404, json!({"error": "unknown_request"}).to_string()),
        (404, json!({"error": "unknown_request"}).to_string()),
    ]);

    let lean_bin = dir.join("lean");
    let lean_dir = dir.join("project");
    let client = HttpExternalVerifier::new(ExternalVerifierConfig {
        trusted: Some(TrustedVerifierConfig {
            url: trusted_url,
            submit_token: submit_token.into(),
            receipt_key: "receipt-secret-0123456789abcdef01234".into(),
            fallback_receipt_keys: vec![],
            pmev_receipt_keys: vec![],
            worker_id: "worker-1".into(),
            capability: "lean4:l1".into(),
            environment_id: "lean436".into(),
            required_modules: BTreeSet::new(),
            same_host_plans: Some(SameHostPlanConfig {
                plans_dir: dir.clone(),
                lean: lean_bin.clone(),
                lake: None,
                directory: lean_dir.clone(),
                revision: "1".repeat(40),
                toolchain: "leanprover/lean4:v4.36.0".into(),
                manifest_sha256: "2".repeat(64),
                timeout_secs: 60,
                memory_mb: 1024,
            }),
        }),
        reconcile_interval: Duration::from_secs(1),
    })
    .unwrap();

    let payload = VerifierLeanPayload {
        request: req.clone(),
        source: "theorem demo : 2 + 2 = 4 := by decide\n".into(),
        signatures: vec!["theorem demo : 2 + 2 = 4".into()],
        allowed_imports: BTreeSet::from(["Mathlib".to_owned()]),
        target_module: None,
        allow_sorry: false,
        submitter_member_id: None,
    };
    let status = client.enqueue_trusted_lean(&payload).await.unwrap();
    assert_eq!(status, "enqueued");

    // Plan JSON written atomically to `<plans_dir>/<sha256(request_id)>.json`,
    // matching `pm-worker::service::plan::LeanPlan`, with 0640 group-readable perms.
    let expected_name = format!(
        "{}.json",
        hex::encode(Sha256::digest(req.request_id.as_bytes()))
    );
    let plan_file = dir.join(&expected_name);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&plan_file).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }
    // A failed enqueue response and a missing status can both precede
    // acceptance. The compensating probe must not remove the worker input.
    assert!(matches!(
        client.enqueue_trusted_lean(&payload).await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    assert!(plan_file.is_file());
    // A pre-dispatch probe can race another caller staging the same plan.
    assert!(matches!(
        client.probe_trusted_status(&req).await,
        Err(DomainError::NotFound(_))
    ));
    assert!(plan_file.is_file());
    let plan: Value = serde_json::from_str(&fs::read_to_string(&plan_file).unwrap()).unwrap();
    assert_eq!(plan["request"], serde_json::to_value(&req).unwrap());
    assert_eq!(plan["source"], payload.source);
    assert_eq!(plan["signatures"], json!(["theorem demo : 2 + 2 = 4"]));
    assert_eq!(plan["allowed_imports"], json!(["Mathlib"]));
    assert_eq!(plan["lean"], lean_bin.to_string_lossy().as_ref());
    assert_eq!(plan["directory"], lean_dir.to_string_lossy().as_ref());
    assert_eq!(plan["toolchain"], "leanprover/lean4:v4.36.0");
    assert_eq!(plan["revision"], "1".repeat(40));
    assert_eq!(plan["manifest_sha256"], "2".repeat(64));
    assert_eq!(plan["timeout_secs"], 60);
    // Mathlib imports automatically promote same-host plan memory_mb to at least 8192 MiB.
    assert_eq!(plan["memory_mb"], 8192);

    // Pure Lean 4 plans without Mathlib preserve the configured memory_mb.
    let mut pure_payload = payload.clone();
    pure_payload.request.request_id = "req-pure-00000001".into();
    pure_payload.allowed_imports = BTreeSet::new();
    let pure_path = write_same_host_lean_plan_sync(
        &SameHostPlanConfig {
            plans_dir: dir.clone(),
            lean: lean_bin.clone(),
            lake: None,
            directory: lean_dir.clone(),
            revision: "1".repeat(40),
            toolchain: "leanprover/lean4:v4.36.0".into(),
            manifest_sha256: "2".repeat(64),
            timeout_secs: 60,
            memory_mb: 1024,
        },
        &pure_payload,
    )
    .unwrap();
    let pure_plan: Value = serde_json::from_str(&fs::read_to_string(&pure_path).unwrap()).unwrap();
    assert_eq!(pure_plan["memory_mb"], 1024);
    let _ = fs::remove_file(&pure_path);

    // Comment-masked source `import Mathlib` promotes memory_mb even when allowed_imports is empty,
    // while commented-out `import Mathlib` does not, and unbalanced comments fail closed to 8192.
    let mut source_mathlib = pure_payload.clone();
    source_mathlib.source =
        "/-/- -/\nimport Mathlib.Data.Nat.Basic\n-- -/\ntheorem t : True := trivial\n".into();
    assert!(payload_requires_mathlib(&source_mathlib));
    let mut commented_mathlib = pure_payload.clone();
    commented_mathlib.source = "-- import Mathlib\ntheorem t : True := trivial\n".into();
    assert!(!payload_requires_mathlib(&commented_mathlib));
    let mut unbalanced_comment = pure_payload.clone();
    unbalanced_comment.source = "/- unterminated\ntheorem t : True := trivial\n".into();
    assert!(payload_requires_mathlib(&unbalanced_comment));

    let entries: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec![expected_name]);

    // Terminal 404 maps to DomainError::NotFound and cleans up the staged plan file.
    assert!(matches!(
        client.poll_trusted_status(&req).await,
        Err(DomainError::NotFound(_))
    ));
    assert!(!plan_file.exists());
    trusted_handle.join().unwrap();

    // Must hit `/v1/enqueue` (NOT `/v1/enqueue-lean`) with the 11-field request.
    let t_reqs = trusted_reqs.lock().unwrap();
    assert_eq!(t_reqs.len(), 5);
    assert_eq!(t_reqs[0].path, "/v1/enqueue");
    let sent_req: VerifierRequestEnvelope = serde_json::from_str(&t_reqs[0].body).unwrap();
    assert_eq!(sent_req, req);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn oversized_same_host_plan_reports_encoded_size_and_limit() {
    let dir = std::env::temp_dir().join(format!(
        "pm-service-oversized-plan-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let payload = VerifierLeanPayload {
        request: sample_request(),
        source: "x".repeat(MAX_SAME_HOST_PLAN_BYTES),
        signatures: vec![],
        allowed_imports: BTreeSet::new(),
        target_module: None,
        allow_sorry: false,
        submitter_member_id: None,
    };
    let error = write_same_host_lean_plan_sync(
        &SameHostPlanConfig {
            plans_dir: dir.clone(),
            lean: dir.join("lean"),
            lake: None,
            directory: dir.clone(),
            revision: "1".repeat(40),
            toolchain: "toolchain".into(),
            manifest_sha256: "2".repeat(64),
            timeout_secs: 60,
            memory_mb: 1024,
        },
        &payload,
    )
    .unwrap_err();
    match error {
        DomainError::BadRequest(message) => {
            assert!(message.starts_with("assembled same-host Lean plan is "));
            assert!(message.contains("exceeds 2097152 bytes"));
        }
        other => panic!("unexpected oversized plan error: {other:?}"),
    }
    let _ = fs::remove_dir_all(&dir);
}
