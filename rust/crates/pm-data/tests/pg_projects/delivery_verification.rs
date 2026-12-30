#[tokio::test]
async fn delivery_verification_and_acceptance_unlock_dispatch_in_either_order() {
    let Some(f) = Fixture::setup("review_order").await else {
        return;
    };
    let cap = "lean4:l1";
    for (index, project) in ["review-first", "in-flight", "verify-first"]
        .into_iter()
        .enumerate()
    {
        let run = |actor, action| f.run_as(project, Some(actor), action);
        run(
            "owner",
            Action::Create {
                title: "Review order".into(),
                members: vec!["a".into()],
                visibility: ProjectVisibility::Private,
            },
        )
        .await
        .unwrap();
        let Action::Bind(bench, mut binding) = binding("input", 0, "v1", true) else {
            unreachable!()
        };
        binding
            .manifest
            .as_mut()
            .unwrap()
            .delivery_kinds
            .insert("report".into(), json!({"auto_verify_capability": cap}));
        run("owner", Action::Bind(bench, binding)).await.unwrap();
        run("owner", new_work("experiment", None)).await.unwrap();

        // A returned, superseded delivery must never be selected for this work.
        run("a", claim(1, 0)).await.unwrap();
        let old = run("a", submit(1, 1, "r1", "first")).await.unwrap();
        run(
            "owner",
            review(
                old["delivery_id"].as_str().unwrap(),
                1,
                Decision::NeedsRevision,
            ),
        )
        .await
        .unwrap();
        run("a", claim(2, 1)).await.unwrap();
        let current = run("a", submit(2, 2, "r2", "second")).await.unwrap();
        let id = current["delivery_id"].as_str().unwrap();
        let sha = current["content_sha256"].as_str().unwrap();
        let accept = || run("owner", review(id, 2, Decision::Accepted));
        let guard = || {
            run(
                "owner",
                Action::DispatchGuard(
                    "experiment".into(),
                    DispatchGuard {
                        guard_id: format!("00112233-4455-4677-8899-aabbccddee{index:02}"),
                        delivery_id: id.into(),
                        work_version: 2,
                        lease_epoch: 2,
                        manifest_version: "v1".into(),
                        bench_id: "input".into(),
                        kind: "test".into(),
                        content_sha256: sha.into(),
                        evidence_level: None,
                        ttl_secs: None,
                    },
                ),
            )
        };
        let blocked = Err(DomainError::Conflict("dispatch_target_not_current".into()));
        if project == "review-first" {
            accept().await.unwrap();
            assert_eq!(guard().await, blocked);
        }
        let list = |env| {
            f.repo
                .list_active_delivery_verifications(cap, env, Some(project), None, 8)
        };
        assert_eq!(
            f.repo
                .skip_superseded_delivery_verifications(cap, Some(project), None)
                .await
                .unwrap(),
            1
        );
        if project == "review-first" {
            for (capability, scope, tier) in [
                ("lean4:other", project, None),
                (cap, "other-project", None),
                (cap, project, Some("heavy")),
            ] {
                assert!(f
                    .repo
                    .list_active_delivery_verifications(capability, "env", Some(scope), tier, 8)
                    .await
                    .unwrap()
                    .is_empty());
            }
            let toggle = |expected_revision, enabled| {
                Action::Bind(
                    "input".into(),
                    Binding {
                        expected_revision,
                        enabled,
                        manifest: None,
                    },
                )
            };
            run("owner", toggle(1, false)).await.unwrap();
            assert!(list("env").await.unwrap().is_empty());
            run("owner", toggle(2, true)).await.unwrap();
        }
        let candidates = list("env").await.unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].delivery_id, id);
        assert_eq!(candidates[0].dispatch_state, "pending_dispatch");
        f.repo
            .mark_delivery_dispatched(project, id, "env", "req", "{}", sha)
            .await
            .unwrap();
        if project == "in-flight" {
            accept().await.unwrap();
        }
        assert_eq!(guard().await, blocked);
        assert!(list("other-env").await.unwrap().is_empty());
        let polling = list("env").await.unwrap();
        assert_eq!(polling.len(), 1);
        assert_eq!(polling[0].dispatch_state, "dispatched");
        assert_eq!(polling[0].verifier_request_id, "req");
        f.repo
            .record_delivery_verification_outcome(
                project,
                id,
                "completed",
                "verified",
                Some("passed"),
                Some(&json!({"outcome": "passed"})),
            )
            .await
            .unwrap();
        if project == "verify-first" {
            assert_eq!(guard().await, blocked);
            accept().await.unwrap();
        }
        assert!(list("env").await.unwrap().is_empty());
        assert_eq!(guard().await.unwrap()["active"], true);
    }
    f.finish().await;
}
