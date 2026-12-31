use super::*;

#[tokio::test]
async fn single_file_private_helper_promotes_while_multi_file_incompatible_fails_closed() {
    let repo = MemMergeRepo::default();
    let mut private_task = sample_merge_task(1);
    private_task.nodes[0].helpers = "private theorem aux : True := by trivial".into();
    *repo.task.lock().unwrap() = Some(private_task);

    let api = Arc::new(ScriptedMergeApi {
        polls: Mutex::new(VecDeque::new()),
        enqueued: Mutex::new(vec![]),
        polled: Mutex::new(vec![]),
        enqueue_error: Mutex::new(None),
    });
    let bridge = ExternalVerifierBridge::new(repo.clone(), api);

    bridge
        .reconcile_merge_locked(&mut String::new(), "lean4:l1", "lean436", Some(100.0))
        .await
        .unwrap();
    assert!(repo.finished.lock().unwrap().is_empty());
    assert_eq!(*repo.promoted.lock().unwrap(), vec![("L-ha-1".into(), 1)]);

    // If another node contains an unscoped `set_option` forbidden in multi_file,
    // assembly fails closed to `finish_merge(Err(...))` rather than promoting.
    let repo_bad = MemMergeRepo::default();
    let mut bad_task = sample_merge_task(2);
    bad_task.nodes[0].decomposed = true;
    bad_task.nodes[0].children = vec!["leaf".into()];
    bad_task.nodes[0].helpers = "private theorem aux : True := by trivial".into();
    bad_task.nodes[0].body = Some("by exact leaf".into());
    bad_task.nodes.push(MergeNode {
        id: "leaf".into(),
        root: false,
        statement: "True".into(),
        imports: vec![],
        deps: vec![],
        children: vec![],
        body: Some("by trivial".into()),
        helpers: "set_option maxHeartbeats 400000".into(),
        decomposed: false,
        seq: 2,
        version: 1,
        lease_epoch: 1,
        verification_run: Some(2),
    });
    *repo_bad.task.lock().unwrap() = Some(bad_task);
    let api_bad = Arc::new(ScriptedMergeApi {
        polls: Mutex::new(VecDeque::new()),
        enqueued: Mutex::new(vec![]),
        polled: Mutex::new(vec![]),
        enqueue_error: Mutex::new(None),
    });
    let bridge_bad = ExternalVerifierBridge::new(repo_bad.clone(), api_bad);
    bridge_bad
        .reconcile_merge_locked(&mut String::new(), "lean4:l1", "lean436", Some(100.0))
        .await
        .unwrap();
    assert!(repo_bad.promoted.lock().unwrap().is_empty());
    assert_eq!(
        *repo_bad.finished.lock().unwrap(),
        vec![("L-ha-1".into(), false)]
    );
}

#[tokio::test]
async fn single_file_kernel_memory_rejection_promotes_while_ordinary_rejection_fails() {
    let repo = MemMergeRepo::default();
    *repo.task.lock().unwrap() = Some(sample_merge_task(1));
    let api = Arc::new(ScriptedMergeApi {
        polls: Mutex::new(VecDeque::from([Ok(TrustedJobStatus::Completed {
            outcome: "failed".into(),
            trusted: true,
            verified: false,
            failure_class: Some("proof_rejected".into()),
            receipt_json: serde_json::json!({
                "detail": "<stdin>:70:2798: error: (kernel) excessive memory consumption detected"
            }),
        })])),
        enqueued: Mutex::new(vec![]),
        polled: Mutex::new(vec![]),
        enqueue_error: Mutex::new(None),
    });
    let bridge = ExternalVerifierBridge::new(repo.clone(), api);
    bridge
        .reconcile_merge_locked(&mut String::new(), "lean4:l1", "lean436", Some(100.0))
        .await
        .unwrap();
    assert!(repo.finished.lock().unwrap().is_empty());
    assert_eq!(*repo.promoted.lock().unwrap(), vec![("L-ha-1".into(), 1)]);

    let repo_reject = MemMergeRepo::default();
    *repo_reject.task.lock().unwrap() = Some(sample_merge_task(1));
    let api_reject = Arc::new(ScriptedMergeApi {
        polls: Mutex::new(VecDeque::from([Ok(TrustedJobStatus::Completed {
            outcome: "failed".into(),
            trusted: true,
            verified: false,
            failure_class: Some("proof_rejected".into()),
            receipt_json: serde_json::json!({ "detail": "<stdin>:10:2: error: unsolved goals" }),
        })])),
        enqueued: Mutex::new(vec![]),
        polled: Mutex::new(vec![]),
        enqueue_error: Mutex::new(None),
    });
    let bridge_reject = ExternalVerifierBridge::new(repo_reject.clone(), api_reject);
    bridge_reject
        .reconcile_merge_locked(&mut String::new(), "lean4:l1", "lean436", Some(100.0))
        .await
        .unwrap();
    assert!(repo_reject.promoted.lock().unwrap().is_empty());
    assert_eq!(
        *repo_reject.finished.lock().unwrap(),
        vec![("L-ha-1".into(), false)]
    );
}

#[tokio::test]
async fn repeated_resource_limits_promote_on_third_attempt_while_exhausted_keeps_retrying() {
    let repo = MemMergeRepo::default();
    *repo.task.lock().unwrap() = Some(sample_merge_task(1));
    let resource_limit = || {
        Ok(TrustedJobStatus::Completed {
            outcome: "infra_fault".into(),
            trusted: true,
            verified: false,
            failure_class: Some("resource_limit".into()),
            receipt_json: Value::Null,
        })
    };
    let api = Arc::new(ScriptedMergeApi {
        polls: Mutex::new(VecDeque::from([
            resource_limit(),
            resource_limit(),
            Ok(TrustedJobStatus::Completed {
                outcome: "infra_fault".into(),
                trusted: true,
                verified: false,
                failure_class: Some("timeout".into()),
                receipt_json: Value::Null,
            }),
        ])),
        enqueued: Mutex::new(vec![]),
        polled: Mutex::new(vec![]),
        enqueue_error: Mutex::new(None),
    });
    let bridge = ExternalVerifierBridge::new(repo.clone(), api);

    // Attempts 1 and 2 defer and increment retry backoff.
    for t in [100.0, 102.0] {
        bridge
            .reconcile_merge_locked(&mut String::new(), "lean4:l1", "lean436", Some(t))
            .await
            .unwrap();
        assert!(repo.promoted.lock().unwrap().is_empty());
    }
    assert_eq!(repo.retries.lock().unwrap()["L-ha-1"].attempt, 3);

    // Attempt 3 promotes to multi_file and clears retries.
    bridge
        .reconcile_merge_locked(&mut String::new(), "lean4:l1", "lean436", Some(110.0))
        .await
        .unwrap();
    assert_eq!(*repo.promoted.lock().unwrap(), vec![("L-ha-1".into(), 1)]);
    assert!(repo.retries.lock().unwrap().is_empty());

    // Queue exhaustion (`failure_class: None`) must NOT promote even at attempt >= 3.
    let repo_exh = MemMergeRepo::default();
    *repo_exh.task.lock().unwrap() = Some(sample_merge_task(1));
    let api_exh = Arc::new(ScriptedMergeApi {
        polls: Mutex::new(VecDeque::from([
            Ok(TrustedJobStatus::Exhausted),
            Ok(TrustedJobStatus::Exhausted),
            Ok(TrustedJobStatus::Exhausted),
        ])),
        enqueued: Mutex::new(vec![]),
        polled: Mutex::new(vec![]),
        enqueue_error: Mutex::new(None),
    });
    let bridge_exh = ExternalVerifierBridge::new(repo_exh.clone(), api_exh);
    for t in [100.0, 102.0, 110.0] {
        bridge_exh
            .reconcile_merge_locked(&mut String::new(), "lean4:l1", "lean436", Some(t))
            .await
            .unwrap();
    }
    assert!(repo_exh.promoted.lock().unwrap().is_empty());
    assert_eq!(repo_exh.retries.lock().unwrap()["L-ha-1"].attempt, 4);
}
