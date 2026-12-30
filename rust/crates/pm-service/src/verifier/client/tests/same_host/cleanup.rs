#[tokio::test]
async fn sweep_stale_same_host_plans_cleans_404_terminal_and_tmp_while_keeping_pending() {
    let dir = std::env::temp_dir().join(format!(
        "pm-service-same-host-gc-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let mut req_gone = sample_request();
    req_gone.request_id = "pmreplan-00000000000000000000000000000001".into();
    let mut req_done = sample_request();
    req_done.request_id = "pmreplan-00000000000000000000000000000002".into();
    let mut req_pending = sample_request();
    req_pending.request_id = "pmreplan-00000000000000000000000000000003".into();

    let plan_cfg = SameHostPlanConfig {
        plans_dir: dir.clone(),
        lean: dir.join("lean"),
        lake: None,
        directory: dir.join("project"),
        revision: "1".repeat(40),
        toolchain: "leanprover/lean4:v4.36.0".into(),
        manifest_sha256: "2".repeat(64),
        timeout_secs: 60,
        memory_mb: 1024,
    };
    let make_payload = |request: VerifierRequestEnvelope| VerifierLeanPayload {
        request,
        source: "theorem demo : True := trivial\n".into(),
        signatures: vec!["theorem demo : True".into()],
        allowed_imports: BTreeSet::new(),
        target_module: None,
        allow_sorry: false,
        submitter_member_id: None,
    };
    let p_gone =
        write_same_host_lean_plan_sync(&plan_cfg, &make_payload(req_gone.clone())).unwrap();
    let p_done =
        write_same_host_lean_plan_sync(&plan_cfg, &make_payload(req_done.clone())).unwrap();
    let p_pending =
        write_same_host_lean_plan_sync(&plan_cfg, &make_payload(req_pending.clone())).unwrap();
    let proof = sample_request();
    let proof_path =
        write_same_host_lean_plan_sync(&plan_cfg, &make_payload(proof.clone())).unwrap();
    let old_proof = VerifierRequestEnvelope {
        request_id: "pmjob-00000000000000000000000000000004".into(),
        ..proof.clone()
    };
    let old_path =
        write_same_host_lean_plan_sync(&plan_cfg, &make_payload(old_proof.clone())).unwrap();
    fs::File::open(&old_path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(86401))
        .unwrap();
    let p_tmp = dir.join(".orphan.json.tmp-123-456-0");
    fs::write(&p_tmp, b"{}").unwrap();

    // Script responses keyed dynamically by request_id because read_dir order is filesystem-dependent.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let gone_id = req_gone.request_id.clone();
    let done_id = req_done.request_id.clone();
    let pending_id = req_pending.request_id.clone();
    let done_req_clone = req_done.clone();
    let pending_req_clone = req_pending.clone();
    let handle = thread::spawn(move || {
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let header_end = loop {
                let n = stream.read(&mut buf).unwrap();
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let header_str = std::str::from_utf8(&raw[..header_end]).unwrap();
            let content_len = header_str
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while raw.len() < header_end + content_len {
                let n = stream.read(&mut buf).unwrap();
                raw.extend_from_slice(&buf[..n]);
            }
            let body: Value =
                serde_json::from_slice(&raw[header_end..header_end + content_len]).unwrap();
            let rid = body["request_id"].as_str().unwrap_or("");
            let (status, resp_body) = if rid == gone_id {
                (404, json!({"error": "not_found"}).to_string())
            } else if rid == done_id {
                (
                    200,
                    json!({"state": "exhausted", "attempts": 3, "request": done_req_clone, "signed": null})
                        .to_string(),
                )
            } else if rid == pending_id {
                (
                    200,
                    json!({"state": "leased", "attempts": 1, "request": pending_req_clone, "signed": null})
                        .to_string(),
                )
            } else {
                panic!("unexpected request_id {rid}");
            };
            let reason = if status == 200 { "OK" } else { "Not Found" };
            let reply = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            stream.write_all(reply.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
    });

    let client = HttpExternalVerifier::new(ExternalVerifierConfig {
        trusted: Some(TrustedVerifierConfig {
            url: format!("http://127.0.0.1:{}", addr.port()),
            submit_token: "submit-secret-0123456789abcdef012345".into(),
            receipt_key: "receipt-secret-0123456789abcdef01234".into(),
            fallback_receipt_keys: vec![],
            pmev_receipt_keys: vec![],
            worker_id: "worker-1".into(),
            capability: "lean4:l1".into(),
            environment_id: "lean436".into(),
            required_modules: BTreeSet::new(),
            same_host_plans: Some(plan_cfg),
        }),
        reconcile_interval: Duration::from_secs(1),
    })
    .unwrap();

    let protected = BTreeSet::from([proof.request_id, old_proof.request_id]);
    let removed = client
        .sweep_stale_same_host_plans(Duration::ZERO, protected)
        .await;
    assert!(proof_path.exists());
    assert!(old_path.exists());
    handle.join().unwrap();

    assert_eq!(
        removed, 3,
        "must remove .tmp, 404, and terminal exhausted plans"
    );
    assert!(!p_tmp.exists());
    assert!(!p_gone.exists());
    assert!(!p_done.exists());
    assert!(p_pending.exists(), "active pending plan must be preserved");
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn same_host_enqueue_ambiguous_failure_retains_plan_while_definitive_reject_deletes() {
    let dir = std::env::temp_dir().join(format!(
        "pm-service-same-host-race-test-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let mut req_ambig = sample_request();
    req_ambig.request_id = "pmjob-ambiguous00000000000000000000001".into();
    let mut req_conflict = sample_request();
    req_conflict.request_id = "pmjob-conflict000000000000000000000002".into();

    // 1) Ambiguous double-503 (/v1/enqueue 503 + fallback /v1/status 503) retains plan file.
    // 2) Definitive 409 conflict removes plan file immediately.
    let (url, _reqs, handle) = spawn_scripted_http_server(vec![
        (503, String::new()),
        (503, String::new()),
        (409, json!({"error": "conflict"}).to_string()),
    ]);
    let client = HttpExternalVerifier::new(ExternalVerifierConfig {
        trusted: Some(TrustedVerifierConfig {
            url,
            submit_token: "submit-secret-0123456789abcdef012345".into(),
            receipt_key: "receipt-secret-0123456789abcdef01234".into(),
            fallback_receipt_keys: vec![],
            pmev_receipt_keys: vec![],
            worker_id: "worker-1".into(),
            capability: "lean4:l1".into(),
            environment_id: "lean436".into(),
            required_modules: BTreeSet::new(),
            same_host_plans: Some(SameHostPlanConfig {
                plans_dir: dir.clone(),
                lean: dir.join("lean"),
                lake: None,
                directory: dir.join("project"),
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

    let payload_ambig = VerifierLeanPayload {
        request: req_ambig.clone(),
        source: "theorem demo : True := trivial\n".into(),
        signatures: vec!["theorem demo : True".into()],
        allowed_imports: BTreeSet::new(),
        target_module: None,
        allow_sorry: false,
        submitter_member_id: None,
    };
    assert!(matches!(
        client.enqueue_trusted_lean(&payload_ambig).await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    let ambig_path = same_host_plan_path(&dir, &req_ambig.request_id);
    assert!(
        ambig_path.exists(),
        "ambiguous 503+503 must retain staged plan file for worker / periodic GC"
    );

    let mut payload_conflict = payload_ambig;
    payload_conflict.request = req_conflict.clone();
    assert!(matches!(
        client.enqueue_trusted_lean(&payload_conflict).await,
        Err(DomainError::Conflict(_))
    ));
    let conflict_path = same_host_plan_path(&dir, &req_conflict.request_id);
    assert!(
        !conflict_path.exists(),
        "definitive 409 conflict must remove staged plan file immediately"
    );

    handle.join().unwrap();
    let _ = fs::remove_dir_all(&dir);
}
