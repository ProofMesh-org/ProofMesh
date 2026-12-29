use super::*;
use sha2::Digest;
use std::{
    collections::VecDeque,
    fs,
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
    thread,
};

pub(super) fn sample_request() -> VerifierRequestEnvelope {
    VerifierRequestEnvelope {
        schema_version: 1,
        request_id: "pmjob-0123456789abcdef0123456789abcdef".into(),
        project_id: "alpha".into(),
        bench_id: "lean4-proof".into(),
        manifest_version: "1".into(),
        work_id: "node-1".into(),
        work_version: 1,
        delivery_id: "vj_0123456789abcdef0123456789abcdef".into(),
        capability: "lean4:l1".into(),
        environment_id: "lean436".into(),
        content_sha256: "a".repeat(64),
    }
}

pub(crate) fn sign_view(req: &VerifierRequestEnvelope, receipt: &Value, key: &str) -> Value {
    let payload = receipt.to_string();
    let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes()).unwrap();
    mac.update(SIGNING_DOMAIN);
    mac.update(payload.as_bytes());
    json!({
        "state": "completed",
        "attempts": 1,
        "request": req,
        "signed": {
            "payload": payload,
            "mac": hex::encode(mac.finalize().into_bytes()),
        }
    })
}

#[derive(Debug, Clone)]
pub(super) struct RecordedHttpRequest {
    pub(super) method: String,
    pub(super) path: String,
    pub(super) auth: Option<String>,
    pub(super) body: String,
}

pub(super) fn spawn_scripted_http_server(
    responses: Vec<(u16, String)>,
) -> (
    String,
    Arc<Mutex<Vec<RecordedHttpRequest>>>,
    thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_bg = Arc::clone(&recorded);
    let mut queue = VecDeque::from(responses);

    let handle = thread::spawn(move || {
        while let Some((status, resp_body)) = queue.pop_front() {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let header_end = loop {
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0, "unexpected EOF reading HTTP headers");
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let header_str = std::str::from_utf8(&raw[..header_end]).unwrap().to_owned();
            let mut lines = header_str.lines();
            let req_line = lines.next().unwrap();
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap().to_owned();
            let path = parts.next().unwrap().to_owned();
            let mut content_length = 0usize;
            let mut auth = None;
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    let k_low = k.trim().to_ascii_lowercase();
                    if k_low == "content-length" {
                        content_length = v.trim().parse().unwrap_or(0);
                    } else if k_low == "authorization" {
                        auth = Some(v.trim().to_owned());
                    }
                }
            }
            while raw.len() < header_end + content_length {
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0, "unexpected EOF reading HTTP body");
                raw.extend_from_slice(&buf[..n]);
            }
            let body =
                String::from_utf8(raw[header_end..header_end + content_length].to_vec()).unwrap();
            recorded_bg.lock().unwrap().push(RecordedHttpRequest {
                method,
                path,
                auth,
                body,
            });

            let reason = match status {
                200 => "OK",
                404 => "Not Found",
                409 => "Conflict",
                _ => "Error",
            };
            let reply = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            stream.write_all(reply.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
    });

    (
        format!("http://127.0.0.1:{}", addr.port()),
        recorded,
        handle,
    )
}

#[test]
fn closure_pass_requires_bound_plan_static_worker_and_artifact_digest() {
    let mut req = sample_request();
    req.capability = "lean4:closure-v1".into();
    let key = "closure-fixture-receipt-secret-0123456789";
    let mut receipt = serde_json::to_value(&req).unwrap();
    receipt["lease_id"] = json!("lease-0000000000000001");
    receipt["worker_id"] = json!("closure-1");
    receipt["epoch"] = json!(1);
    receipt["attempt"] = json!(1);
    receipt["outcome"] = json!("passed");
    receipt["trusted"] = json!(true);
    receipt["detail"] = json!(format!("sha256:{}", "b".repeat(64)));
    let view = sign_view(&req, &receipt, key);
    assert!(matches!(
        verify_signed_status(&view, &req, &[key], "closure-1").unwrap(),
        TrustedJobStatus::Completed { verified: true, .. }
    ));
    assert!(verify_signed_status(&view, &req, &[key], "*").is_err());
    for (field, value) in [
        ("work_version", json!(2)),
        ("content_sha256", json!("c".repeat(64))),
        ("environment_id", json!("other")),
        ("epoch", json!(0)),
    ] {
        let mut stale = receipt.clone();
        stale[field] = value;
        let view = sign_view(&req, &stale, key);
        assert!(verify_signed_status(&view, &req, &[key], "closure-1").is_err());
    }
    for detail in [
        Value::Null,
        json!("sha256:abc"),
        json!(format!("sha256:{}", "z".repeat(64))),
    ] {
        receipt["detail"] = detail;
        let view = sign_view(&req, &receipt, key);
        assert!(matches!(
            verify_signed_status(&view, &req, &[key], "closure-1").unwrap(),
            TrustedJobStatus::Completed {
                verified: false,
                ..
            }
        ));
    }
}

#[test]
fn verifies_signed_receipt_key_rotation_and_rejects_tampering() {
    let req = sample_request();
    let mut receipt = serde_json::to_value(&req).unwrap();
    receipt.as_object_mut().unwrap().extend(
        json!({
            "lease_id": "lease-0000000000000001",
            "worker_id": "trusted-1",
            "epoch": 1,
            "attempt": 1,
            "outcome": "passed",
            "trusted": true
        })
        .as_object()
        .unwrap()
        .clone(),
    );
    let key_v1 = "k1-receipt-secret-0123456789abcdef";
    let key_v2 = "k2-receipt-secret-fedcba9876543210";
    let view = sign_view(&req, &receipt, key_v1);

    // Primary key match.
    let status = verify_signed_status(&view, &req, &[key_v1], "trusted-1").unwrap();
    assert!(matches!(
        status,
        TrustedJobStatus::Completed { verified: true, .. }
    ));

    // Rotated key verifies historical receipt via fallback key.
    let status = verify_signed_status(&view, &req, &[key_v2, key_v1], "trusted-1").unwrap();
    assert!(matches!(
        status,
        TrustedJobStatus::Completed { verified: true, .. }
    ));

    // The lab result is authentic execution evidence, not a Lean proof.
    let mut lab = req.clone();
    lab.capability = "sample:experiment".into();
    lab.bench_id = "sample-experiment".into();
    let mut lab_receipt = receipt.clone();
    lab_receipt["capability"] = json!(lab.capability);
    lab_receipt["bench_id"] = json!(lab.bench_id);
    let lab_view = sign_view(&lab, &lab_receipt, key_v1);
    assert!(matches!(
        verify_signed_status(&lab_view, &lab, &[key_v1], "trusted-1").unwrap(),
        TrustedJobStatus::Completed { outcome, verified: false, trusted: true, .. }
            if outcome == "passed"
    ));

    // Wildcard pool mode (`*`) accepts any valid worker_id on L1/L1-glue,
    // while non-L1 capabilities still require an exact worker_id match.
    let mut dynamic_receipt = receipt.clone();
    dynamic_receipt["worker_id"] = json!("draft-402247418ddd");
    let dynamic_view = sign_view(&req, &dynamic_receipt, key_v1);
    assert!(matches!(
        verify_signed_status(&dynamic_view, &req, &[key_v1], "*").unwrap(),
        TrustedJobStatus::Completed {
            verified: true,
            trusted: true,
            ..
        }
    ));
    assert!(verify_signed_status(&lab_view, &lab, &[key_v1], "*").is_err());

    // Unified `lean4:l1-draft` status returns unsigned DraftCompleted and
    // rejects any response that tries to attach a signed receipt.
    let mut draft_req = req.clone();
    draft_req.capability = "lean4:l1-draft".into();
    let draft_view = json!({
        "state": "completed",
        "attempts": 1,
        "request": draft_req,
        "signed": null,
        "draft_result": {
            "outcome": "passed",
            "failure_class": null,
            "detail": null,
            "worker_id": "draft-402247418ddd",
            "trusted": false
        }
    });
    assert_eq!(
        verify_signed_status(&draft_view, &draft_req, &[key_v1], "*").unwrap(),
        TrustedJobStatus::DraftCompleted {
            outcome: "passed".into(),
            failure_class: None,
            detail: None,
            worker_id: Some("draft-402247418ddd".into()),
            peak_rss_mb: None,
        }
    );
    let mut bad_signed_draft = draft_view;
    bad_signed_draft["signed"] = json!({"payload": "{}", "mac": "00"});
    assert!(verify_signed_status(&bad_signed_draft, &draft_req, &[key_v1], "*").is_err());

    // Wrong key, wrong worker, or tampered binding fails closed.
    assert!(verify_signed_status(&view, &req, &[key_v2], "trusted-1").is_err());
    assert!(verify_signed_status(&view, &req, &[key_v1], "other-worker").is_err());

    let mut tampered_receipt = receipt.clone();
    tampered_receipt["content_sha256"] = json!("b".repeat(64));
    let tampered_view = sign_view(&req, &tampered_receipt, key_v1);
    assert!(verify_signed_status(&tampered_view, &req, &[key_v1], "trusted-1").is_err());

    let mut untrusted_pass = receipt.clone();
    untrusted_pass["trusted"] = json!(false);
    let untrusted_view = sign_view(&req, &untrusted_pass, key_v1);
    assert!(verify_signed_status(&untrusted_view, &req, &[key_v1], "trusted-1").is_err());

    for (field, value) in [
        ("lease_id", json!("lease-other")),
        ("lease_id", json!("lease-0000000000000000")),
        ("lease_id", json!("lease-000000000000000A")),
        ("failure_class", json!(true)),
        ("outcome", json!("infra_fault")),
        ("attempt", json!(0)),
    ] {
        let mut invalid = receipt.clone();
        invalid[field] = value;
        let invalid_view = sign_view(&req, &invalid, key_v1);
        assert!(verify_signed_status(&invalid_view, &req, &[key_v1], "trusted-1").is_err());
    }

    // `infra_fault` with `trusted: true` is permitted by pm-verifier-contract and yields `verified: false`.
    let mut infra_receipt = receipt;
    infra_receipt["outcome"] = json!("infra_fault");
    infra_receipt["failure_class"] = json!("environment");
    let infra_view = sign_view(&req, &infra_receipt, key_v1);
    assert!(matches!(
        verify_signed_status(&infra_view, &req, &[key_v1], "trusted-1").unwrap(),
        TrustedJobStatus::Completed {
            verified: false,
            ..
        }
    ));
}

#[test]
fn debug_redacts_verifier_secrets() {
    let cfg = ExternalVerifierConfig {
        trusted: Some(TrustedVerifierConfig {
            url: "http://127.0.0.1:8791".into(),
            submit_token: "submit-secret-0123456789abcdef012345".into(),
            receipt_key: "receipt-secret-0123456789abcdef01234".into(),
            fallback_receipt_keys: vec!["old-receipt-secret-0123456789abcdef".into()],
            worker_id: "worker-1".into(),
            capability: "lean4:l1".into(),
            environment_id: "lean436".into(),
            required_modules: BTreeSet::new(),
            same_host_plans: None,
        }),
        reconcile_interval: Duration::from_secs(2),
    };
    let rendered = format!("{cfg:?}");
    for secret in [
        "submit-secret-0123456789abcdef012345",
        "receipt-secret-0123456789abcdef01234",
        "old-receipt-secret-0123456789abcdef",
    ] {
        assert!(!rendered.contains(secret), "leaked {secret}: {rendered}");
    }
    assert!(rendered.contains("[REDACTED]"));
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
