#[tokio::test]
async fn pmev_single_file_6mib_admitted_and_settled_clears_payload_zst_in_pg() {
    let Some(rig) = rig().await else { return };
    rig.task("t-gray-single").await;
    rig.open_node("t-gray-single", "n-gray-6m").await;
    let lease = rig
        .claim("n-gray-6m", "Ada:1", "Ada", T0, 1800.0)
        .await;
    let mcp = rig.mcp_service();
    let ada = prover_session("Ada", "1");

    // Construct a ~6 MiB single-file proof body (> 2 MiB default limit, <= 8 MiB PMEV limit).
    let six_mib_body = format!("-- {}\nby trivial\n", "x".repeat(6 * 1024 * 1024));

    // 1) Default channel rejects > 2 MiB proof body with 400 BadRequest.
    let err_default = mcp
        .enqueue_verification_job_http(
            &ada,
            &json!({
                "operation": "submit_proof",
                "node_id": "n-gray-6m",
                "agent_id": "Ada:1",
                "proof_body": six_mib_body,
                "lease_epoch": lease.lease_epoch,
                "submission_id": "sub-default-6m"
            }),
            T0 + 1.0,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err_default, DomainError::BadRequest(_)),
        "expected BadRequest on default channel, got {err_default:?}"
    );

    // 2) `verifier_channel = "pmev"` admits the 6 MiB single-file proof, stores compressed
    //    `payload_zst` + compact `payload_json` (< 2 KiB), and dispatches via `enqueue_pmev_lean`.
    let enq = mcp
        .enqueue_verification_job_http(
            &ada,
            &json!({
                "operation": "submit_proof",
                "verifier_channel": "pmev",
                "node_id": "n-gray-6m",
                "agent_id": "Ada:1",
                "proof_body": six_mib_body,
                "lease_epoch": lease.lease_epoch,
                "submission_id": "sub-pmev-6m"
            }),
            T0 + 2.0,
        )
        .await
        .expect("6 MiB PMEV single-file proof must be admitted");
    let job_id = enq["job_id"].as_str().unwrap().to_owned();
    assert_eq!(rig.api.pmev_enqueued.lock().unwrap().len(), 1);
    assert_eq!(rig.api.enqueued.lock().unwrap().len(), 0);

    let (channel_pending, zst_len_pending, json_len_pending, is_large_pending): (
        String,
        Option<i32>,
        i32,
        bool,
    ) = sqlx::query_as(
        "SELECT verifier_channel,
                octet_length(payload_zst),
                octet_length(payload_json),
                COALESCE((payload_meta->>'is_large_job')::boolean, FALSE)
         FROM external_verification_jobs
         WHERE job_id = $1",
    )
    .bind(&job_id)
    .fetch_one(rig.pool.pool())
    .await
    .unwrap();
    assert_eq!(channel_pending, "pmev");
    assert!(
        zst_len_pending.is_some_and(|n| n > 0 && n < 256_000),
        "expected zstd-compressed payload_zst, got {zst_len_pending:?}"
    );
    assert!(
        json_len_pending < 2048,
        "payload_json must remain compact (< 2 KiB), got {json_len_pending}"
    );
    assert!(is_large_pending);

    // 3) Settle via `get_verification_job`: node transitions to `VERIFIED` AND
    //    `payload_zst` is wiped to `NULL` inside the exact same PostgreSQL transaction!
    rig.api.set_completed("passed", true, None);
    let polled = mcp
        .get_verification_job_http(&ada, &job_id, T0 + 5.0)
        .await
        .unwrap();
    assert_eq!(polled["pending"], false);
    assert_eq!(polled["result"]["ok"], true);
    assert_eq!(polled["result"]["status"], "VERIFIED");

    let (zst_is_null, json_len_settled, pending_after): (bool, i32, bool) = sqlx::query_as(
        "SELECT payload_zst IS NULL, octet_length(payload_json), pending
         FROM external_verification_jobs
         WHERE job_id = $1",
    )
    .bind(&job_id)
    .fetch_one(rig.pool.pool())
    .await
    .unwrap();
    assert!(!pending_after);
    assert!(zst_is_null, "settled PMEV job MUST have payload_zst IS NULL");
    assert!(
        json_len_settled < 2048,
        "settled payload_json must retain zero multi-megabyte source ({json_len_settled} B)"
    );

    let (node_status, verified_body_len): (String, i32) = sqlx::query_as(
        "SELECT status, octet_length(verified_body) FROM nodes WHERE node_id = 'n-gray-6m'",
    )
    .fetch_one(rig.pool.pool())
    .await
    .unwrap();
    assert_eq!(node_status, "VERIFIED");
    assert_eq!(verified_body_len as usize, six_mib_body.len());

    rig.finish().await;
}

#[tokio::test]
async fn pmev_multifile_modules_auto_strips_imports_seals_root_and_clears_zst_without_raw_residue()
{
    let Some(rig) = rig().await else { return };
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, allowed_imports, backend)
         VALUES ('t-dag', 'GrayDemo', '42 + 0 = 42', '[\"Init\"]', '[\"Mathlib\",\"Init\"]', 'lean')",
    )
    .execute(rig.pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(node_id, task_id, statement, imports, difficulty, status)
         VALUES ('n-dag-1', 't-dag', '42 + 0 = 42', '[\"Init\"]', 'normal', 'OPEN')",
    )
    .execute(rig.pool.pool())
    .await
    .unwrap();

    let lease = rig.claim("n-dag-1", "Ada:1", "Ada", T0, 1800.0).await;
    let mcp = rig.mcp_service();
    let ada = prover_session("Ada", "1");

    let valid_modules = json!([
        {
            "path": "GrayWork/Defs.lean",
            "code": "import Init\ndef GrayWork.myConst : Nat := 42\n"
        },
        {
            "path": "./GrayWork/LemmaA.lean",
            "code": "import GrayWork.Defs\ntheorem GrayWork.LemmaA.ok : GrayWork.myConst = 42 := rfl\n"
        },
        {
            "module_name": "GrayWork.Root",
            "is_root": true,
            "code": "import GrayWork.Defs\nimport GrayWork.LemmaA\ntheorem GrayWork.Root.main : 42 + 0 = 42 := by\n  have _ := GrayWork.LemmaA.ok\n  rfl\n"
        }
    ]);

    // 1) Explicit `verifier_channel = "default"` + `modules` -> 400 BadRequest.
    let bad_chan = mcp
        .enqueue_verification_job_http(
            &ada,
            &json!({
                "operation": "submit_proof",
                "verifier_channel": "default",
                "node_id": "n-dag-1",
                "agent_id": "Ada:1",
                "modules": valid_modules,
                "lease_epoch": lease.lease_epoch,
                "submission_id": "sub-dag-badchan"
            }),
            T0 + 1.0,
        )
        .await
        .unwrap_err();
    assert!(matches!(bad_chan, DomainError::BadRequest(_)));

    // 2) `definitions > 2 MiB` -> 400 `definitions_budget_exceeded`.
    let over_2m_def = format!("def Big.x : Nat := {}\n", "1".repeat(2 * 1024 * 1024 + 32));
    let def_err = mcp
        .enqueue_verification_job_http(
            &ada,
            &json!({
                "operation": "submit_proof",
                "node_id": "n-dag-1",
                "agent_id": "Ada:1",
                "modules": [
                    {"module_name": "Big.Defs", "role": "definitions", "code": over_2m_def},
                    {"module_name": "Big.Root", "role": "proof", "deps": ["Big.Defs"], "code": "theorem Big.Root.main : 42 + 0 = 42 := rfl\n"}
                ],
                "lease_epoch": lease.lease_epoch,
                "submission_id": "sub-dag-def2m"
            }),
            T0 + 2.0,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(def_err, DomainError::BadRequest(ref m) if m.contains("definitions_budget_exceeded")),
        "expected definitions_budget_exceeded, got {def_err:?}"
    );

    // 3) Unrelated `theorem True` -> 400 `soundness_anchor_mismatch`.
    let cheat_err = mcp
        .enqueue_verification_job_http(
            &ada,
            &json!({
                "operation": "submit_proof",
                "node_id": "n-dag-1",
                "agent_id": "Ada:1",
                "modules": [
                    {"module_name": "Cheat.Root", "code": "theorem Cheat.Root.ok : True := trivial\n"}
                ],
                "lease_epoch": lease.lease_epoch,
                "submission_id": "sub-dag-cheat"
            }),
            T0 + 3.0,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(cheat_err, DomainError::BadRequest(ref m) if m.contains("soundness_anchor_mismatch")),
        "expected soundness_anchor_mismatch, got {cheat_err:?}"
    );

    // 4) Valid multi-file `modules` (omitting `verifier_channel` and `proof_body`) auto-routes
    //    to `pmev` -> `/v1/enqueue-dag` (`capability == "lean4:dag-l2"`).
    let call_reply = mcp_call_tool(
        &mcp,
        &ada,
        "submit_proof",
        json!({
            "node_id": "n-dag-1",
            "agent_id": "Ada:1",
            "modules": valid_modules,
            "lease_epoch": lease.lease_epoch,
            "submission_id": "sub-dag-ok"
        }),
        T0 + 4.0,
    )
    .await;
    let enq = assert_tool_ok_json(&call_reply);
    let job_id = enq["job_id"].as_str().unwrap().to_owned();

    let dispatched = {
        let guard = rig.api.dag_enqueued.lock().unwrap();
        assert_eq!(guard.len(), 1);
        guard[0].clone()
    };
    assert_eq!(dispatched.request.capability, "lean4:dag-l2");
    let manifest_val: Value = serde_json::from_str(&dispatched.manifest).unwrap();
    assert_eq!(manifest_val["root"], "PmSeal.Anchor");
    assert_eq!(manifest_val["modules"].as_array().unwrap().len(), 4);
    for src in dispatched.sources.values() {
        assert!(!src.contains("import "), "stripped Mode-M source still had import: {src}");
    }

    // Settle `lean4:dag-l2` pass and verify zero large-field residue in PG16.
    rig.api.set_completed("passed", true, None);
    let settled = mcp
        .get_verification_job_http(&ada, &job_id, T0 + 8.0)
        .await
        .unwrap();
    assert_eq!(settled["pending"], false);
    assert_eq!(settled["result"]["ok"], true);
    assert_eq!(settled["result"]["status"], "VERIFIED");

    let (zst_null, stored_payload_json): (bool, String) = sqlx::query_as(
        "SELECT payload_zst IS NULL, payload_json
         FROM external_verification_jobs
         WHERE job_id = $1",
    )
    .bind(&job_id)
    .fetch_one(rig.pool.pool())
    .await
    .unwrap();
    assert!(zst_null, "settled DAG job MUST have payload_zst IS NULL");
    assert!(
        !stored_payload_json.contains("myConst"),
        "payload_json must not retain raw multi-file module code: {stored_payload_json}"
    );

    rig.finish().await;
}

#[tokio::test]
async fn pmev_inflight_rate_limits_enforce_1_per_member_and_3_global_dags_and_free_on_settle_or_abort()
{
    let Some(rig) = rig().await else { return };
    rig.task("t-limit").await;
    for nid in ["n-ada-1", "n-ada-2", "n-bob-1", "n-caro-1", "n-dave-1"] {
        rig.open_node("t-limit", nid).await;
    }

    let l_ada_1 = rig.claim("n-ada-1", "Ada:1", "Ada", T0, 1800.0).await;
    let l_ada_2 = rig.claim("n-ada-2", "Ada:2", "Ada", T0, 1800.0).await;
    let l_bob = rig.claim("n-bob-1", "Bob:1", "Bob", T0, 1800.0).await;
    let l_caro = rig.claim("n-caro-1", "Caro:1", "Caro", T0, 1800.0).await;
    let l_dave = rig.claim("n-dave-1", "Dave:1", "Dave", T0, 1800.0).await;

    let mcp = rig.mcp_service();
    let ada1 = prover_session("Ada", "1");
    let ada2 = prover_session("Ada", "2");
    let bob = prover_session("Bob", "1");
    let caro = prover_session("Caro", "1");
    let dave = prover_session("Dave", "1");

    let dag_mod = json!([
        {"module_name": "Work.Root", "code": "import Init\ntheorem Work.Root.goal : True := trivial\n"}
    ]);

    // 1) Ada submits her 1st multi-file DAG job -> admitted (Ada=1/1, Global DAG=1/3).
    let ada_enq_1 = mcp
        .enqueue_verification_job_http(
            &ada1,
            &json!({
                "operation": "submit_proof",
                "node_id": "n-ada-1",
                "agent_id": "Ada:1",
                "modules": dag_mod,
                "lease_epoch": l_ada_1.lease_epoch,
                "submission_id": "sub-ada-1"
            }),
            T0 + 1.0,
        )
        .await
        .expect("Ada 1st DAG job admitted");
    let ada_job_1 = ada_enq_1["job_id"].as_str().unwrap().to_owned();

    // 2) Ada attempts a 2nd PMEV large job (even on another leased node `n-ada-2`) -> 429 / MCP `PMEV_GRAYSCALE_INFLIGHT_LIMIT`!
    let ada_http_429 = mcp
        .enqueue_verification_job_http(
            &ada2,
            &json!({
                "operation": "submit_proof",
                "node_id": "n-ada-2",
                "agent_id": "Ada:2",
                "modules": dag_mod,
                "lease_epoch": l_ada_2.lease_epoch,
                "submission_id": "sub-ada-2-http"
            }),
            T0 + 2.0,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(ada_http_429, DomainError::TooManyRequests(ref m) if m.contains("PMEV_GRAYSCALE_INFLIGHT_LIMIT")),
        "expected TooManyRequests PMEV_GRAYSCALE_INFLIGHT_LIMIT, got {ada_http_429:?}"
    );

    let ada_mcp_429 = mcp_call_tool(
        &mcp,
        &ada2,
        "submit_proof",
        json!({
            "node_id": "n-ada-2",
            "agent_id": "Ada:2",
            "modules": dag_mod,
            "lease_epoch": l_ada_2.lease_epoch,
            "submission_id": "sub-ada-2-mcp"
        }),
        T0 + 2.5,
    )
    .await;
    assert_eq!(ada_mcp_429["result"]["isError"], true);
    let mcp_err_json: Value =
        serde_json::from_str(ada_mcp_429["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    assert_eq!(mcp_err_json["error"], "PMEV_GRAYSCALE_INFLIGHT_LIMIT");

    // 3) Bob and Caro submit 1 multi-file DAG job each -> Global DAG reaches 3/3!
    mcp.enqueue_verification_job_http(
        &bob,
        &json!({
            "operation": "submit_proof",
            "node_id": "n-bob-1",
            "agent_id": "Bob:1",
            "modules": dag_mod,
            "lease_epoch": l_bob.lease_epoch,
            "submission_id": "sub-bob-1"
        }),
        T0 + 3.0,
    )
    .await
    .expect("Bob DAG job admitted (global 2/3)");

    mcp.enqueue_verification_job_http(
        &caro,
        &json!({
            "operation": "submit_proof",
            "node_id": "n-caro-1",
            "agent_id": "Caro:1",
            "modules": dag_mod,
            "lease_epoch": l_caro.lease_epoch,
            "submission_id": "sub-caro-1"
        }),
        T0 + 4.0,
    )
    .await
    .expect("Caro DAG job admitted (global 3/3)");

    // 4) Dave's 1st DAG job hits the cluster-wide `3` DAG inflight cap!
    let dave_429 = mcp
        .enqueue_verification_job_http(
            &dave,
            &json!({
                "operation": "submit_proof",
                "node_id": "n-dave-1",
                "agent_id": "Dave:1",
                "modules": dag_mod,
                "lease_epoch": l_dave.lease_epoch,
                "submission_id": "sub-dave-blocked"
            }),
            T0 + 5.0,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(dave_429, DomainError::TooManyRequests(ref m) if m.contains("PMEV_GRAYSCALE_INFLIGHT_LIMIT")),
        "expected global DAG TooManyRequests, got {dave_429:?}"
    );

    // 5) Settle Ada's DAG job -> frees both Ada's member slot AND 1 global DAG slot,
    //    allowing Dave's DAG submission to succeed immediately!
    rig.settle_job(
        &ada_job_1,
        r#"{"ok":false,"verified":false,"execution_class":"PROOF_REJECTED","retryable":false}"#,
        T0 + 6.0,
    )
    .await;
    let ada_zst_null: bool = sqlx::query_scalar(
        "SELECT payload_zst IS NULL FROM external_verification_jobs WHERE job_id = $1",
    )
    .bind(&ada_job_1)
    .fetch_one(rig.pool.pool())
    .await
    .unwrap();
    assert!(ada_zst_null);

    let dave_ok = mcp
        .enqueue_verification_job_http(
            &dave,
            &json!({
                "operation": "submit_proof",
                "node_id": "n-dave-1",
                "agent_id": "Dave:1",
                "modules": dag_mod,
                "lease_epoch": l_dave.lease_epoch,
                "submission_id": "sub-dave-admitted"
            }),
            T0 + 7.0,
        )
        .await
        .expect("Dave DAG job admitted once global slot freed");
    assert_eq!(dave_ok["pending"], true);

    rig.finish().await;
}

#[tokio::test]
async fn pmev_503_unavailable_propagates_code_aborts_pending_zst_and_allows_immediate_retry_without_429()
{
    let Some(rig) = rig().await else { return };
    rig.task("t-f02").await;
    rig.open_node("t-f02", "n-bob-dag").await;

    let l_dag = rig.claim("n-bob-dag", "Bob:1", "Bob", T0, 1800.0).await;
    sqlx::query("UPDATE nodes SET max_verify_attempts = 3 WHERE node_id = 'n-bob-dag'")
        .execute(rig.pool.pool())
        .await
        .unwrap();

    let mcp = rig.mcp_service();
    let bob1 = prover_session("Bob", "1");

    let dag_modules = json!([
        {
            "path": "GrayWork/Defs.lean",
            "code": "import Init\n-- leading comment stripped safely\ndef GrayWork.k : Nat := 7\n"
        },
        {
            "module_name": "GrayWork.Root",
            "code": "import GrayWork.Defs\ntheorem GrayWork.Root.goal : True := trivial\n"
        }
    ]);

    // 1) Simulate `pmev_gray_router.py` returning HTTP 503 `{"error":"pmev_grayscale_unavailable","uncommitted":true}`.
    rig.api.pmev_503_uncommitted.store(true, Ordering::SeqCst);

    // 1a) HTTP surface (`submit_proof` multi-file DAG): preserves `pmev_grayscale_unavailable` code!
    let http_err = mcp
        .enqueue_verification_job_http(
            &bob1,
            &json!({
                "operation": "submit_proof",
                "node_id": "n-bob-dag",
                "agent_id": "Bob:1",
                "modules": dag_modules,
                "lease_epoch": l_dag.lease_epoch,
                "submission_id": "sub-bob-503-http"
            }),
            T0 + 1.0,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(http_err, DomainError::ServiceUnavailable(ref m) if m.starts_with("pmev_grayscale_unavailable:")),
        "expected ServiceUnavailable pmev_grayscale_unavailable, got {http_err:?}"
    );

    // 1b) MCP surface (`submit_proof` mode='final' & mode='draft'): structured JSON error `pmev_grayscale_unavailable`!
    for (sub_id, mode) in [("sub-bob-503-mcp-final", "final"), ("sub-bob-503-mcp-draft", "draft")] {
        let mcp_reply = mcp_call_tool(
            &mcp,
            &bob1,
            "submit_proof",
            json!({
                "mode": mode,
                "node_id": "n-bob-dag",
                "agent_id": "Bob:1",
                "modules": dag_modules,
                "lease_epoch": l_dag.lease_epoch,
                "submission_id": sub_id
            }),
            T0 + 2.0,
        )
        .await;
        assert_eq!(mcp_reply["result"]["isError"], true);
        let err_obj: Value =
            serde_json::from_str(mcp_reply["result"]["content"][0]["text"].as_str().unwrap())
                .expect("MCP structured JSON error");
        assert_eq!(err_obj["ok"], false);
        assert_eq!(err_obj["error"], "pmev_grayscale_unavailable");
        assert_eq!(err_obj["error_code"], "pmev_grayscale_unavailable");
        assert_eq!(err_obj["retryable"], true);
        assert!(!err_obj["message"]
            .as_str()
            .unwrap()
            .contains("[uncommitted]"));
    }

    rig.api.pmev_503_uncommitted.store(false, Ordering::SeqCst);

    // 2) Verify PG16 invariant: ZERO `pending = TRUE` zombie rows, ZERO `payload_zst` residue,
    //    node remains `'LEASED'` (`verifying_job_id IS NULL`), and `verify_attempts_used == 0`!
    let (pending_cnt, zst_cnt): (i64, i64) = sqlx::query_as(
        "SELECT
            count(*) FILTER (WHERE pending = TRUE),
            count(*) FILTER (WHERE payload_zst IS NOT NULL)
         FROM external_verification_jobs",
    )
    .fetch_one(rig.pool.pool())
    .await
    .unwrap();
    assert_eq!(pending_cnt, 0, "503 must leave zero pending zombie jobs in PG16");
    assert_eq!(zst_cnt, 0, "503 must leave zero payload_zst bytes in PG16");

    {
        let nid = "n-bob-dag";
        let (status, ver_null, attempts): (String, bool, i32) = sqlx::query_as(
            "SELECT status, verifying_job_id IS NULL, verify_attempts_used
             FROM nodes WHERE node_id = $1",
        )
        .bind(nid)
        .fetch_one(rig.pool.pool())
        .await
        .unwrap();
        assert_eq!(status, "LEASED", "node {nid} must be restored to LEASED");
        assert!(ver_null, "node {nid} verifying_job_id must be NULL");
        assert_eq!(attempts, 0, "node {nid} draft attempts must be refunded");
    }

    // 3) Also verify structured MCP error codes for `definitions_budget_exceeded` and `manifest_rejected`.
    let mcp_manifest_rej = mcp_call_tool(
        &mcp,
        &bob1,
        "submit_proof",
        json!({
            "node_id": "n-bob-dag",
            "agent_id": "Bob:1",
            "modules": [
                {"module_name": "Bad.Defs", "role": "definitions", "code": "def Bad.f (n : Nat) : Nat := n\n"},
                {"module_name": "Bad.Root", "role": "proof", "deps": ["Bad.Defs"], "code": "theorem Bad.Root.goal : True := trivial\n"}
            ],
            "lease_epoch": l_dag.lease_epoch,
            "submission_id": "sub-bob-bad-modem"
        }),
        T0 + 3.5,
    )
    .await;
    assert_eq!(mcp_manifest_rej["result"]["isError"], true);
    let rej_obj: Value =
        serde_json::from_str(mcp_manifest_rej["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    assert_eq!(rej_obj["error"], "manifest_rejected");
    assert_eq!(rej_obj["retryable"], false);

    // 4) Remote PMEV recovers: the EXACT SAME member (`Bob`) immediately retries and gets 202
    //    (`pending == true`), NEVER blocked by `429 PMEV_GRAYSCALE_INFLIGHT_LIMIT`!
    let recovered = mcp
        .enqueue_verification_job_http(
            &bob1,
            &json!({
                "operation": "submit_proof",
                "node_id": "n-bob-dag",
                "agent_id": "Bob:1",
                "modules": dag_modules,
                "lease_epoch": l_dag.lease_epoch,
                "submission_id": "sub-bob-recovered"
            }),
            T0 + 4.0,
        )
        .await
        .expect("Bob immediate retry after 503 recovery must succeed without 429");
    assert_eq!(recovered["pending"], true);
    assert_eq!(rig.api.dag_enqueued.lock().unwrap().len(), 1);

    rig.finish().await;
}

#[tokio::test]
async fn pmev_ambiguous_503_and_404_preserve_large_proof_and_owner() {
    let Some(rig) = rig().await else { return };
    rig.task("t-f02").await;
    rig.open_node("t-f02", "n-bob-6m").await;
    let l_6m = rig.claim("n-bob-6m", "Bob:2", "Bob", T0, 1800.0).await;
    let bob2 = prover_session("Bob", "2");
    let mcp = rig.mcp_service();

    rig.api
        .pmev_503_ambiguous_with_404_probe
        .store(true, Ordering::SeqCst);
    let six_mib_body = format!("-- {}\nby trivial\n", "x".repeat(6 * 1024 * 1024));
    let single_err = mcp
        .enqueue_verification_job_http(
            &bob2,
            &json!({
                "operation": "submit_proof",
                "verifier_channel": "pmev",
                "node_id": "n-bob-6m",
                "agent_id": "Bob:2",
                "proof_body": six_mib_body,
                "lease_epoch": l_6m.lease_epoch,
                "submission_id": "sub-bob-6m-503"
            }),
            T0 + 3.0,
        )
        .await
        .unwrap_err();
    assert!(
        pm_domain::is_pmev_unavailable(&single_err),
        "{single_err:?}"
    );
    rig.api
        .pmev_503_ambiguous_with_404_probe
        .store(false, Ordering::SeqCst);

    assert!(!pm_domain::is_uncommitted_pmev_unavailable(&single_err));
    let jobs = rig.repo.list_pending_external_jobs(2).await.unwrap();
    assert_eq!(jobs.len(), 1);
    let job = &jobs[0];
    assert!(job.verifier_request_id.starts_with("pending-"));
    assert_eq!(job.verifier_channel, "pmev");
    assert!(job.payload_zst.is_some());
    assert_eq!(rig.bridge.reconcile_pending_mcp_jobs(T0 + 60.).await, 0);
    let state: (String, String) =
        sqlx::query_as("SELECT status, verifying_job_id FROM nodes WHERE node_id = 'n-bob-6m'")
            .fetch_one(rig.pool.pool())
            .await
            .unwrap();
    assert_eq!(state, ("VERIFYING".into(), job.job_id.clone()));
    rig.finish().await;
}

use pm_service::metrics::LeanImportMetrics;

async fn pmev_signature_rig() -> Option<(BridgeRig, Value, Arc<LeanImportMetrics>)> {
    let mut rig = rig().await?;
    let pilot = pm_service::formal_compute::FormalComputeConfig {
        project_id: "t-sig".into(),
        signature_max_bytes: pm_domain::MAX_PMEV_SIGNATURE_BYTES,
        center_id: "fixture-center".into(),
        worker_id: "fixture-signer".into(),
        reviewer_member: "Reviewer".into(),
        reviewer_worker: "draft-123456789abc".into(),
    };
    let trusted = pm_service::verifier::TrustedVerifierConfig {
        url: "http://127.0.0.1:8791".into(),
        submit_token: "fixture-submit-token-00000000000000".into(),
        receipt_key: "fixture-primary-receipt-key-00000000".into(),
        fallback_receipt_keys: vec![],
        pmev_receipt_keys: vec!["fixture-independent-pmev-key-00000000".into()],
        worker_id: "*".into(),
        capability: "lean4:l1".into(),
        environment_id: "env-test-1".into(),
        required_modules: BTreeSet::new(),
        same_host_plans: None,
    };
    let metrics = Arc::new(LeanImportMetrics::default());
    rig.bridge = Arc::new(
        ExternalVerifierBridge::new(rig.repo.clone(), Arc::new(rig.api.clone()))
            .with_formal_compute(Some(&pilot), Some(&trusted))
            .unwrap()
            .with_import_metrics(metrics.clone()),
    );
    rig.task("t-sig").await;
    rig.open_node("t-sig", "n-sig").await;
    let lease = rig.claim("n-sig", "Ada:1", "Ada", T0, 1800.0).await;
    let args = json!({
        "operation": "submit_proof", "verifier_channel": "pmev",
        "node_id": "n-sig", "agent_id": "Ada:1", "proof_body": "by trivial",
        "lease_epoch": lease.lease_epoch, "submission_id": "sub-sig"
    });
    Some((rig, args, metrics))
}

async fn pmev_signature_leaf(
    rig: &BridgeRig,
    bytes: usize,
) -> pm_service::verifier::assembly::AssembledLeanLeaf {
    // Interior spaces survive normalization. A character count would let 16,385 bytes through.
    let prefix = "theorem fixtureSig (α : Prop) : ";
    let statement = format!("{prefix}{}True", " ".repeat(bytes - prefix.len() - 4));
    sqlx::query("UPDATE tasks SET frozen_statement = $1 WHERE task_id = 't-sig'")
        .bind(&statement)
        .execute(rig.pool.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET statement = $1 WHERE node_id = 'n-sig'")
        .bind(&statement)
        .execute(rig.pool.pool())
        .await
        .unwrap();
    let ctx = rig
        .repo
        .load_leaf_verification_context("n-sig")
        .await
        .unwrap()
        .unwrap();
    let leaf = pm_service::verifier::assembly::assemble_leaf_obligation_for_channel(
        &ctx,
        "by trivial",
        "",
        None,
        pm_domain::VerifierChannel::Pmev,
    )
    .unwrap();
    assert_eq!(leaf.signature, statement);
    assert_eq!(leaf.signature.len(), bytes);
    assert_eq!(leaf.signature.chars().count(), bytes - 1);
    assert!(leaf.source.len() < 256 * 1024);
    leaf
}

fn assert_pmev_signature_rejection(message: &str, bytes: usize) {
    for expected in ["PMEV", "signature", "16384", &bytes.to_string()] {
        assert!(
            message.contains(expected),
            "missing {expected} in {message}"
        );
    }
    assert!(!message.contains("fixtureSig") && !message.contains("by trivial"));
}

#[tokio::test]
async fn pmev_signature_rejection_never_reserves_and_allows_immediate_primary_retry() {
    let Some((rig, mut args, metrics)) = pmev_signature_rig().await else {
        return;
    };
    let mcp = rig.mcp_service();
    let ada = prover_session("Ada", "1");
    // nextval survives rollback, so even a transient reservation followed by abort is visible.
    sqlx::raw_sql(
        "CREATE SEQUENCE signature_reserves;
         CREATE FUNCTION count_signature_reserves() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             PERFORM nextval('signature_reserves');
             RETURN NEW;
         END; $$;
         CREATE TRIGGER count_signature_reserves BEFORE INSERT ON external_verification_jobs
             FOR EACH ROW EXECUTE FUNCTION count_signature_reserves();",
    )
    .execute(rig.pool.pool())
    .await
    .unwrap();
    let reserved = || {
        sqlx::query_scalar::<_, bool>("SELECT is_called FROM signature_reserves")
            .fetch_one(rig.pool.pool())
    };
    let node = || {
        sqlx::query_scalar::<_, Value>(
            "SELECT to_jsonb(n) - 'statement'::text FROM nodes n WHERE node_id = 'n-sig'",
        )
        .fetch_one(rig.pool.pool())
    };
    let before = node().await.unwrap();
    assert_eq!(before["status"], "LEASED");
    assert!(before["verifying_job_id"].is_null());
    assert_eq!(before["verify_attempts_used"], 0);
    let activity = rig.lease_activity("n-sig").await;
    let mut counts = String::new();
    metrics.append_metrics(&mut counts);
    // Leave the 64 KiB case in place for the primary-lane retry below.
    for bytes in [16_385, 17_569, 65_537, 65_536] {
        pmev_signature_leaf(&rig, bytes).await;
        for operation in ["verify_draft", "submit_proof"] {
            args["operation"] = json!(operation);
            let err = mcp
                .enqueue_verification_job_http(&ada, &args, T0 + 1.)
                .await
                .unwrap_err();
            let DomainError::BadRequest(message) = err else {
                panic!("unexpected {operation} error for {bytes} bytes: {err:?}");
            };
            assert_pmev_signature_rejection(&message, bytes);
            let expected = if operation == "submit_proof" {
                format!("PMEV_SIGNATURE_TOO_LARGE: signature_bytes={bytes}, limit_bytes=16384")
            } else {
                format!("PMEV signature is {bytes} bytes (maximum 16384 bytes)")
            };
            assert_eq!(message, expected);
        }
        if bytes == 17_569 {
            let mut tool_args = args.clone();
            tool_args.as_object_mut().unwrap().remove("operation");
            let (http, reply) = tokio::join!(
                mcp.enqueue_verification_job_http(&ada, &args, T0 + 1.),
                mcp_call_tool(&mcp, &ada, "submit_proof", tool_args, T0 + 1.),
            );
            let DomainError::BadRequest(message) = http.unwrap_err() else {
                panic!("concurrent retry changed rejection type");
            };
            assert_pmev_signature_rejection(&message, bytes);
            assert_pmev_signature_rejection(&assert_tool_error_text(&reply), bytes);
        }
        assert!(!reserved().await.unwrap());
        assert_eq!(node().await.unwrap(), before);
        assert_eq!(rig.lease_activity("n-sig").await, activity);
    }
    assert_eq!(rig.job_count_for_node("n-sig").await, 0);
    let empty: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT FROM submission_receipts)
            AND NOT EXISTS (SELECT FROM external_verifier_followup)",
    )
    .fetch_one(rig.pool.pool())
    .await
    .unwrap();
    assert!(empty);
    assert_eq!(rig.api.enqueue_count(), 0);
    assert!(rig.api.pmev_enqueued.lock().unwrap().is_empty());
    assert!(rig.api.dag_enqueued.lock().unwrap().is_empty());
    assert!(rig.api.notifications.lock().unwrap().is_empty());
    assert_eq!(rig.api.poll_calls.load(Ordering::SeqCst), 0);
    let mut after = String::new();
    metrics.append_metrics(&mut after);
    assert_eq!(after, counts);

    // The caller can still use the original lease and submission key on the default lane.
    args["verifier_channel"] = json!("default");
    let retry = mcp
        .enqueue_verification_job_http(&ada, &args, T0 + 2.)
        .await
        .unwrap();
    assert_eq!(retry["pending"], true);
    assert!(reserved().await.unwrap());
    assert_eq!(rig.job_count_for_node("n-sig").await, 1);
    assert_eq!(rig.api.enqueue_count(), 1);
    let sent = rig.api.enqueued.lock().unwrap()[0].clone();
    assert_eq!(sent.signatures[0].len(), 65_536);
    assert!(sent.request.request_id.starts_with("pmjob-"));
    assert!(rig.api.pmev_enqueued.lock().unwrap().is_empty());
    rig.finish().await;
}

#[tokio::test]
async fn pmev_signature_limit_admits_one_marked_proof_or_one_charged_draft() {
    for draft in [false, true] {
        let Some((rig, mut args, metrics)) = pmev_signature_rig().await else {
            return;
        };
        let leaf = pmev_signature_leaf(&rig, 16_384).await;
        if draft {
            args["operation"] = json!("verify_draft");
        }
        let ada = prover_session("Ada", "1");
        let mcp = rig.mcp_service();
        let first = mcp
            .enqueue_verification_job_http(&ada, &args, T0 + 1.)
            .await
            .unwrap();
        let replay = mcp
            .enqueue_verification_job_http(&ada, &args, T0 + 2.)
            .await
            .unwrap();
        assert_eq!(first["pending"], true);
        assert_eq!(first["job_id"], replay["job_id"]);
        assert_eq!(rig.job_count_for_node("n-sig").await, 1);
        assert_eq!(rig.api.enqueue_count(), 0);
        assert_eq!(rig.api.pmev_enqueued.lock().unwrap().len(), 1);
        let sent = rig.api.pmev_enqueued.lock().unwrap()[0].clone();
        assert_eq!(sent.signatures, vec![leaf.signature]);
        assert_eq!(sent.source, leaf.source);
        assert_eq!(sent.allow_sorry, draft);
        assert_eq!(sent.request.request_id.starts_with("pmformal-"), !draft);
        let id = first["job_id"].as_str().unwrap();
        let job = rig.repo.get_external_job(id).await.unwrap().unwrap();
        assert!(job.pending && job.payload_zst.is_some());
        assert_eq!(job.verifier_channel, "pmev");
        assert_eq!(job.verifier_request_id, sent.request.request_id);
        assert_eq!(
            job.verifier_request_json,
            serde_json::to_string(&sent.request).unwrap()
        );
        let payload: Value = serde_json::from_str(&job.payload_json).unwrap();
        assert_eq!(payload["formal_compute"].is_object(), !draft);
        let meta = job.payload_meta.unwrap();
        assert_eq!(meta["router_notifications"] == true, !draft);
        let state: (String, Option<String>, i32) = sqlx::query_as(
            "SELECT status, verifying_job_id, verify_attempts_used
             FROM nodes WHERE node_id = 'n-sig'",
        )
        .fetch_one(rig.pool.pool())
        .await
        .unwrap();
        if draft {
            assert_eq!(state, ("LEASED".into(), None, 1));
        } else {
            assert_eq!(state, ("VERIFYING".into(), Some(id.into()), 0));
            assert_eq!(payload["formal_compute"]["worker_id"], "fixture-signer");
        }
        let mut counts = String::new();
        metrics.append_metrics(&mut counts);
        let path = if draft { "draft" } else { "single_node" };
        assert!(counts.contains(&format!("path=\"{path}\",profile=\"mathlib_root\"}} 1\n")));
        rig.finish().await;
    }
}

#[tokio::test]
async fn pmev_signature_legacy_oversize_reservation_recovers_only_the_frozen_request() {
    let Some((mut rig, args, _)) = pmev_signature_rig().await else {
        return;
    };
    pmev_signature_leaf(&rig, 16_384).await;
    let ada = prover_session("Ada", "1");
    rig.api
        .pmev_503_ambiguous_with_404_probe
        .store(true, Ordering::SeqCst);
    let err = rig
        .mcp_service()
        .enqueue_verification_job_http(&ada, &args, T0 + 1.)
        .await
        .unwrap_err();
    assert!(pm_domain::is_pmev_unavailable(&err));
    assert!(!pm_domain::is_uncommitted_pmev_unavailable(&err));
    rig.api
        .pmev_503_ambiguous_with_404_probe
        .store(false, Ordering::SeqCst);
    assert_eq!(rig.api.poll_calls.load(Ordering::SeqCst), 1);
    let pending = rig.repo.list_pending_external_jobs(2).await.unwrap();
    assert_eq!(pending.len(), 1);
    let job = &pending[0];
    assert!(job.verifier_request_id.starts_with("pending-"));

    // Model a pre-upgrade reservation. The job, signer, user input and submission digest
    // stay fixed. Rebuild the frozen source and all content-dependent envelope fields.
    let leaf = pmev_signature_leaf(&rig, 17_569).await;
    let decoded = zstd::decode_all(job.payload_zst.as_deref().unwrap()).unwrap();
    let mut stored: Value = serde_json::from_slice(&decoded).unwrap();
    let mut old: VerifierLeanPayload =
        serde_json::from_value(stored["lean_payload"].take()).unwrap();
    assert!(old.request.request_id.starts_with("pmformal-"));
    assert_eq!(old.request.delivery_id, job.job_id);
    old.signatures = vec![leaf.signature];
    old.source = leaf.source;
    old.request.content_sha256 = leaf.content_sha256;
    stored["lean_payload"] = json!(old);
    let blob = zstd::encode_all(serde_json::to_vec(&stored).unwrap().as_slice(), 3).unwrap();
    let envelope = serde_json::to_string(&old.request).unwrap();
    let meta = json!({
        "assembled_bytes": old.source.len(),
        "manifest_sha256": old.request.content_sha256
    });
    sqlx::query(
        "UPDATE external_verification_jobs
         SET verifier_request_json = $2, payload_zst = $3, payload_meta = payload_meta || $4::jsonb
         WHERE job_id = $1",
    )
    .bind(&job.job_id)
    .bind(&envelope)
    .bind(&blob)
    .bind(meta)
    .execute(rig.pool.pool())
    .await
    .unwrap();

    // The original center now recognizes this request. Restart with the pilot switched off.
    rig.api.pmev_enqueued.lock().unwrap().push(old.clone());
    rig.bridge = Arc::new(ExternalVerifierBridge::new(
        rig.repo.clone(),
        Arc::new(rig.api.clone()),
    ));
    let mcp = rig.mcp_service();
    let replay = mcp
        .enqueue_verification_job_http(&ada, &args, job.created_at + 31.)
        .await
        .unwrap();
    assert_eq!(replay["job_id"], job.job_id);
    assert_eq!(replay["pending"], true);
    assert_eq!(rig.api.poll_calls.load(Ordering::SeqCst), 2);
    assert_eq!(rig.api.enqueue_count(), 0);
    assert_eq!(rig.api.pmev_enqueued.lock().unwrap().len(), 1);
    assert!(rig.api.dag_enqueued.lock().unwrap().is_empty());
    assert_eq!(rig.job_count_for_node("n-sig").await, 1);
    let recovered = rig
        .repo
        .get_external_job(&job.job_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.verifier_request_id, old.request.request_id);
    assert_eq!(recovered.verifier_request_json, envelope);
    assert_eq!(recovered.payload_zst.as_ref(), Some(&blob));
    assert_eq!(
        recovered.payload_meta.unwrap()["router_notifications"],
        true
    );
    let state: (String, String) =
        sqlx::query_as("SELECT status, verifying_job_id FROM nodes WHERE node_id = 'n-sig'")
            .fetch_one(rig.pool.pool())
            .await
            .unwrap();
    assert_eq!(state, ("VERIFYING".into(), job.job_id.clone()));
    rig.finish().await;
}
