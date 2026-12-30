#[tokio::test]
async fn report_failure_validates_count_evidence_before_writing() {
    let ctx = Ctx::new();
    let actor = Ctx::session("Ada", "prover");
    let args = json!({
        "node_id":"n1", "failure_class":"STATEMENT_FALSE", "lease_epoch":7,
        "count_counterexample":{
            "instance":" n = 2 ", "reproduction":" enumerate both elements ",
            "lhs_lower_bound":2, "rhs_upper_bound":1
        }
    });
    let mut no_epoch = args.clone();
    no_epoch.as_object_mut().unwrap().remove("lease_epoch");
    let mut wrong_class = args.clone();
    wrong_class["failure_class"] = json!("LOCAL_STUCK");
    let mut equal = args.clone();
    equal["count_counterexample"]["lhs_lower_bound"] = json!(1);
    for bad in [no_epoch, wrong_class, equal] {
        let reply = ctx.tool(&actor, "report_failure", bad, 100.0).await;
        assert_eq!(reply["result"]["isError"], true, "{reply}");
    }
    ctx.assert_connected_not_working("Ada", 100.0);
    assert!(ctx.repo.reported_failures.lock().unwrap().is_empty());

    let reply = ctx.tool(&actor, "report_failure", args, 110.0).await;
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let payload: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["counterexample_disposition"], "PENDING");
    ctx.assert_working("Ada", 110.0);
    let reports = ctx.repo.reported_failures.lock().unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].lease_epoch, Some(7));
    assert!(reports[0].release);
    let evidence = reports[0].count_counterexample.as_ref().unwrap();
    assert_eq!(evidence.instance, "n = 2");
    assert_eq!(evidence.reproduction, "enumerate both elements");
    assert_eq!((evidence.lhs_lower_bound, evidence.rhs_upper_bound), (2, 1));
}

#[tokio::test]
async fn report_failure_success_and_empty_search_count_as_work_but_failures_do_not() {
    let ctx = Ctx::new();
    let ada = Ctx::session("Ada", "prover");
    let rf = ctx
        .tool(
            &ada,
            "report_failure",
            json!({"node_id":"n1","failure_class":"LOCAL_STUCK"}),
            100.0,
        )
        .await;
    assert_eq!(rf["result"]["isError"], false, "{rf}");
    assert!(ctx.repo.reported_failures.lock().unwrap()[0]
        .count_counterexample
        .is_none());
    assert!(!rf.to_string().contains("counterexample_disposition"));
    ctx.assert_working("Ada", 100.0);

    // Failed report_failure (invalid failure_class) does not refresh last_work_at.
    let bad_rf = ctx
        .tool(
            &ada,
            "report_failure",
            json!({"node_id":"n1","failure_class":"NOPE"}),
            200.0,
        )
        .await;
    assert_eq!(bad_rf["result"]["isError"], true);
    let e = ctx.entry("Ada", 200.0).unwrap();
    assert_eq!(
        e.last_work_at,
        Some(100.0),
        "failed report_failure must not move last_work_at"
    );

    // Empty search results still count as substantive research work.
    let bob = Ctx::session("Bob", "prover");
    let s = ctx
        .tool(
            &bob,
            "search_knowledge",
            json!({"scope":"lemmas","query":"ring"}),
            110.0,
        )
        .await;
    assert_eq!(s["result"]["isError"], false);
    ctx.assert_working("Bob", 110.0);

    // Failed search (empty query rejected natively) -> connected only.
    let cara = Ctx::session("Cara", "prover");
    let bad_s = ctx
        .tool(
            &cara,
            "search_knowledge",
            json!({"scope":"lemmas","query":"  "}),
            120.0,
        )
        .await;
    assert_eq!(bad_s["result"]["isError"], true);
    ctx.assert_connected_not_working("Cara", 120.0);
}
