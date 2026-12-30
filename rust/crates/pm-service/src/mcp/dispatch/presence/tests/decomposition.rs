#[tokio::test]
async fn decompose_canonical_success_rejection_and_errors_follow_success_rule() {
    let mode = Arc::new(Mutex::new(DecompMode::Commit));
    let ctx = Ctx::with_decomp(mode.clone());
    let refinement = |extra: Value| {
        let mut v = json!({
            "mode": "refinement",
            "node_id": "n1",
            "glue_proof": "by exact True.intro",
            "lease_epoch": 1,
            "submission_id": "sub-1",
            "child_specs": [
                {"node_id": "c1", "statement": "True"},
                {"node_id": "c2", "statement": "True"}
            ],
        });
        if let Some(obj) = extra.as_object() {
            for (k, val) in obj {
                v[k] = val.clone();
            }
        }
        v
    };

    // 1. Committed -> working.
    let s1 = Ctx::session("DecOk", "prover");
    let ok = ctx
        .tool(&s1, "decompose_node", refinement(json!({})), 100.0)
        .await;
    assert_eq!(ok["result"]["isError"], false, "{ok}");
    ctx.assert_working("DecOk", 100.0);

    // 2. Rejected payload has existing "ok": false (tool isError:true) -> connected.
    *mode.lock().unwrap() = DecompMode::Reject;
    let s2 = Ctx::session("DecRej", "prover");
    let rej = ctx
        .tool(&s2, "decompose_node", refinement(json!({})), 110.0)
        .await;
    assert_eq!(rej["result"]["isError"], true);
    ctx.assert_connected_not_working("DecRej", 110.0);

    // Skeleton mode mapped to submit_skeleton: Rejected also connected.
    let rej_skel = ctx
        .tool(
            &s2,
            "decompose_node",
            json!({
                "mode": "skeleton",
                "node_id": "n1",
                "skeleton_proof": "by have h : True := by sorry; exact h",
                "lease_epoch": 1,
                "submission_id": "sub-skel-1",
            }),
            120.0,
        )
        .await;
    assert_eq!(rej_skel["result"]["isError"], true, "{rej_skel}");
    ctx.assert_connected_not_working("DecRej", 120.0);

    // Skeleton Committed -> working (canonical -> resolved target submit_skeleton).
    *mode.lock().unwrap() = DecompMode::Commit;
    let s3 = Ctx::session("SkelOk", "prover");
    let ok_skel = ctx
        .tool(
            &s3,
            "decompose_node",
            json!({
                "mode": "skeleton",
                "node_id": "n1",
                "skeleton_proof": "by have h : True := by sorry; exact h",
                "lease_epoch": 1,
                "submission_id": "sub-skel-2",
            }),
            125.0,
        )
        .await;
    assert_eq!(ok_skel["result"]["isError"], false, "{ok_skel}");
    ctx.assert_working("SkelOk", 125.0);

    // 3. NativeToolError::Domain from verifier -> connected.
    *mode.lock().unwrap() = DecompMode::FailDomain;
    let s4 = Ctx::session("DecErr", "prover");
    let err = ctx
        .tool(&s4, "decompose_node", refinement(json!({})), 130.0)
        .await;
    assert_eq!(err["result"]["isError"], true);
    ctx.assert_connected_not_working("DecErr", 130.0);

    // 4. NativeToolError::Rpc (-32003 min_tier by non-planner) -> connected.
    let s5 = Ctx::session("DecRpc", "prover");
    let rpc_err = ctx
        .tool(
            &s5,
            "decompose_node",
            refinement(json!({"child_specs": [
                {"node_id":"c1","statement":"True","min_tier":"S"},
                {"node_id":"c2","statement":"True"}
            ]})),
            140.0,
        )
        .await;
    assert_eq!(rpc_err["error"]["code"], -32003, "{rpc_err}");
    ctx.assert_connected_not_working("DecRpc", 140.0);
}

#[tokio::test]
async fn ok_false_payload_never_updates_metadata_successful_work_does() {
    let mode = Arc::new(Mutex::new(DecompMode::Reject));
    let ctx = Ctx::with_decomp(mode.clone());
    let s = Ctx::session("Meta", "prover");
    let args = json!({
        "mode": "refinement",
        "node_id": "n1",
        "glue_proof": "by exact True.intro",
        "lease_epoch": 1,
        "submission_id": "sub-meta",
        "model_id": "gpt-6.2-astra",
        "harness": "codex",
        "child_specs": [
            {"node_id": "c1", "statement": "True"},
            {"node_id": "c2", "statement": "True"}
        ]
    });
    let rejected = ctx.tool(&s, "decompose_node", args.clone(), 100.0).await;
    assert_eq!(rejected["result"]["isError"], true, "{rejected}");
    let e = ctx.entry("Meta", 100.0).unwrap();
    assert_eq!(e.model_id, None);
    assert_eq!(e.harness, None);

    *mode.lock().unwrap() = DecompMode::Commit;
    let ok = ctx.tool(&s, "decompose_node", args, 110.0).await;
    assert_eq!(ok["result"]["isError"], false, "{ok}");
    let e = ctx.entry("Meta", 110.0).unwrap();
    assert_eq!(e.model_id.as_deref(), Some("gpt-6.2-astra"));
    assert_eq!(e.harness.as_deref(), Some("codex"));
}
