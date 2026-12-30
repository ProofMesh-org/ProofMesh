use super::*;
use std::collections::BTreeMap;

#[test]
fn clip_snapshot_text_strips_nul_control_chars_on_char_boundaries() {
    let raw = format!("\u{0}{}\n", "é".repeat(80));
    let clipped = clip_snapshot_text(&raw, 64, &[]);
    assert_eq!(clipped, "é".repeat(32));
    assert_eq!(clipped.len(), 64);
}

#[test]
fn etags_ignore_worker_last_seen_and_heartbeat_timestamps() {
    let mut verifiers_a = json!({
        "workers": [{
            "worker_id": "w-1",
            "status": "ONLINE",
            "last_heartbeat_at": 100.0,
            "last_seen": 100.0,
        }],
        "queued": {"count": 0, "max_wait_ms": 10},
    });
    let mut verifiers_b = verifiers_a.clone();
    verifiers_b["workers"][0]["last_heartbeat_at"] = json!(250.0);
    verifiers_b["workers"][0]["last_seen"] = json!(250.0);
    assert_eq!(
        super::super::verifiers_etag(&verifiers_a),
        super::super::verifiers_etag(&verifiers_b),
    );

    let snap_a = json!({
        "runtime": {"server_time": 100.0, "uptime_seconds": 10.0},
        "online": {"verifiers": {"queued": {"count": 0, "max_wait_ms": 5}}},
        "leaderboards": {
            "verifiers": [{
                "worker_id": "w-1",
                "status": "ONLINE",
                "last_heartbeat_at": 100.0,
                "last_seen": 100.0,
            }]
        }
    });
    let mut snap_b = snap_a.clone();
    snap_b["runtime"]["server_time"] = json!(250.0);
    snap_b["leaderboards"]["verifiers"][0]["last_heartbeat_at"] = json!(250.0);
    snap_b["leaderboards"]["verifiers"][0]["last_seen"] = json!(250.0);
    assert_eq!(snapshot_etag(&snap_a, false), snapshot_etag(&snap_b, false));
    // Mutating an actual worker field must still change the ETag.
    verifiers_a["workers"][0]["status"] = json!("OFFLINE");
    assert_ne!(
        super::super::verifiers_etag(&verifiers_a),
        super::super::verifiers_etag(&verifiers_b),
    );
}

#[test]
fn python_json_and_etag_preserve_exact_wide_integers() {
    let a = (1u128 << 64) + 7;
    let b = (1u128 << 64) + 8;
    let mut encoded_a = String::new();
    python_json(
        &json!({"tokens": a, "float": 100.0, "sci": 1e-5, "big_sci": 1e20, "neg": -42}),
        &mut encoded_a,
    );
    assert_eq!(
        encoded_a,
        r#"{"big_sci": 1e+20, "float": 100.0, "neg": -42, "sci": 1e-05, "tokens": 18446744073709551623}"#,
    );
    let snap_a = json!({"tokens": {"self_reported_total": a}});
    let snap_b = json!({"tokens": {"self_reported_total": b}});
    assert_ne!(snapshot_etag(&snap_a, false), snapshot_etag(&snap_b, false));
}

#[test]
fn admin_presence_is_counted_and_researchers_are_canonicalized() {
    use pm_domain::{ActiveLeaseRecord, ContributionEvent, ContributionNode, MemberPresenceRecord};

    let info = RuntimeInfo {
        service: pm_domain::SERVICE_NAME.to_string(),
        version: pm_domain::HOST_VERSION.to_string(),
        api_mode: "headless".to_string(),
        database_backend: "postgresql".to_string(),
        backend: "lean".to_string(),
        verifier_mode: "remote".to_string(),
        public_dashboard: true,
        auth_required: true,
        github_login: false,
        endpoints: pm_domain::RuntimeEndpoints::default(),
    };
    let svc = LiveService::new(
        (),
        pm_data::MockSystemRepository::new(info),
        &crate::auth::StaticTokenConfig::default(),
        crate::live::tiers::TierConfig::default(),
    );
    let now = 1_000.0;
    let mut raw = ClusterLiveRaw {
        presence: vec![
            MemberPresenceRecord {
                member_key: "OpsAdmin".into(),
                role: "admin".into(),
                roles: vec!["admin".into()],
                harness: "cli".into(),
                model_id: "m".into(),
                last_seen_at: now - 5.0,
                last_action: "manage_task".into(),
            },
            MemberPresenceRecord {
                member_key: "Ada".into(),
                role: "prover".into(),
                roles: vec!["prover".into()],
                harness: "cli".into(),
                model_id: "m".into(),
                last_seen_at: now - 5.0,
                last_action: "claim_node".into(),
            },
        ],
        active_leases: vec![ActiveLeaseRecord {
            node_id: "n1".into(),
            task_id: "t1".into(),
            claimed_by: Some("Ada:prover-1".into()),
            model_id: "m".into(),
            model_family: Some("f".into()),
            harness: Some("cli".into()),
            lease_expires_at: now + 600.0,
            lease_epoch: 1,
            member_key: Some("Ada".into()),
            last_seen_at: Some(now - 5.0),
            last_action: "claim_node".into(),
        }],
        researchers: vec![
            "Ada:research-1".into(),
            " Ada ".into(),
            "Carl:slot-2".into(),
            "   ".into(),
        ],
        ..Default::default()
    };
    raw.contributions.nodes.push(ContributionNode {
        node_id: "n-admin".into(),
        contributor: Some("OpsAdmin".into()),
        difficulty: "normal".into(),
        status: "VERIFIED".into(),
        ..Default::default()
    });
    raw.contributions.events.push(ContributionEvent {
        operator: "Carl:slot-2".into(),
        kind: "claimed".into(),
        tokens_used: 10,
        ..Default::default()
    });

    let window = Window {
        now,
        started: 0.0,
        seconds: 300.0,
        public: false,
        tasks_summary: false,
        leaderboards: true,
        viewer_member: Some("OpsAdmin".into()),
        admin: true,
    };
    let (_, prover_keys) = super::super::presence::provers_with_tiers(
        &svc,
        &raw,
        &window,
        &svc.tier_snapshot().config,
    );
    let union = super::super::presence::online_member_union(&raw, &prover_keys);
    let legacy = super::super::presence::legacy_online_members(&raw);
    let expected: BTreeSet<String> = ["Ada", "Carl", "OpsAdmin"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert_eq!(union, expected);
    assert_eq!(legacy, expected);

    raw.tasks = ["ACTIVE", "MERGED", "ACTIVE"]
        .map(|status| pm_domain::TaskSummaryRecord {
            status: status.into(),
            ..Default::default()
        })
        .to_vec();
    let snap = project(&svc, raw, vec![], window, None).unwrap();
    assert_eq!(
        snap["outcomes"]["task_status_counts"],
        json!({"ACTIVE":2,"MERGED":1})
    );
    assert!(snap.get("tasks_summary").is_none());
    assert_eq!(snap["online"]["planners"]["count"], 1);
    assert_eq!(
        snap["online"]["planners"]["members"][0]["member"],
        "OpsAdmin"
    );
    assert_eq!(snap["online"]["provers"]["count"], 1);
    assert_eq!(snap["online"]["provers"]["members"][0]["member"], "Ada");
    // Ada is counted once (in researcher bucket, not double-counted in prover).
    assert_eq!(snap["online"]["role_counts"]["planner"], 1);
    assert_eq!(snap["online"]["role_counts"]["prover"], 0);
    assert_eq!(snap["online"]["role_counts"]["researcher"], 2);
    assert_eq!(snap["online"]["total_nodes"], 3);

    let board = snap["leaderboards"]["members"].as_array().unwrap();
    let is_online = |name: &str| {
        board
            .iter()
            .find(|r| r["member"] == name)
            .unwrap_or_else(|| panic!("missing leaderboard row for {name}"))["online"]
            .as_bool()
            .unwrap()
    };
    assert!(is_online("OpsAdmin"));
    assert!(is_online("Carl"));
}

#[test]
fn snapshot_etag_ignores_volatile_verifier_and_presence_fields() {
    let a = json!({
        "runtime": {"version": "4.2.0", "host_started_at": 1000.0},
        "online": {
            "provers": {
                "count": 1,
                "members": [{"member": "Ada", "last_action": "claim_node"}]
            }
        },
        "leaderboards": {
            "verifiers": [{
                "worker_id": "w1",
                "status": "ONLINE",
                "last_heartbeat_at": 1001.0,
                "capacity_expires_at": 1091.0,
                "hardware_at": 1000.0,
                "last_selfcheck": 950.0,
                "selfcheck_due_at": 1550.0,
                "cooldown_until": 0.0,
            }]
        }
    });
    let b = json!({
        "runtime": {"version": "4.2.0", "host_started_at": 2000.0},
        "online": {
            "provers": {
                "count": 1,
                "members": [{"member": "Ada", "last_action": "heartbeat"}]
            }
        },
        "leaderboards": {
            "verifiers": [{
                "worker_id": "w1",
                "status": "ONLINE",
                "last_heartbeat_at": 1030.0,
                "capacity_expires_at": 1120.0,
                "hardware_at": 1020.0,
                "last_selfcheck": 1010.0,
                "selfcheck_due_at": 1610.0,
                "cooldown_until": 5.0,
            }]
        }
    });
    assert_eq!(snapshot_etag(&a, false), snapshot_etag(&b, false));
    assert_eq!(snapshot_etag(&a, true), snapshot_etag(&b, true));
}

#[test]
fn public_live_hides_queue_metrics_by_member_and_worker_while_private_keeps_them() {
    use crate::live::verifiers::ExternalVerifierPoolSnapshot;
    use pm_data::MockSystemRepository;
    use pm_domain::{RuntimeEndpoints, HOST_VERSION, SERVICE_NAME};

    let info = RuntimeInfo {
        service: SERVICE_NAME.to_string(),
        version: HOST_VERSION.to_string(),
        api_mode: "headless".to_string(),
        database_backend: "postgresql".to_string(),
        backend: "lean".to_string(),
        verifier_mode: "remote".to_string(),
        public_dashboard: true,
        auth_required: true,
        github_login: false,
        endpoints: RuntimeEndpoints::default(),
    };
    let svc = LiveService::new(
        (),
        MockSystemRepository::new(info),
        &StaticTokenConfig::default(),
        TierConfig::default(),
    );
    let pool = ExternalVerifierPoolSnapshot {
        online_workers: 1,
        total_workers: 1,
        attempt_classes: BTreeMap::from([("DONE".into(), 7), ("ENV_FAULT".into(), 2)]),
        queue_metrics_by_worker: BTreeMap::from([(
            "secret-worker-xyz".into(),
            BTreeMap::from([("DONE".into(), 7)]),
        )]),
        queue_metrics_by_member: BTreeMap::from([(
            "secret-member-abc".into(),
            BTreeMap::from([("DONE".into(), 7)]),
        )]),
        ..Default::default()
    };

    let public_snap = project(
        &svc,
        ClusterLiveRaw::default(),
        vec![],
        Window {
            now: 1000.0,
            started: 0.0,
            seconds: 300.0,
            public: true,
            tasks_summary: false,
            leaderboards: false,
            viewer_member: None,
            admin: false,
        },
        Some(&pool),
    )
    .unwrap();
    let pub_qm = &public_snap["online"]["verifiers"]["queue_metrics"];
    assert_eq!(pub_qm["by_class"]["DONE"], 7);
    assert_eq!(pub_qm["by_worker"], json!({}));
    assert_eq!(pub_qm["by_member"], json!({}));
    let pub_text = public_snap.to_string();
    assert!(!pub_text.contains("secret-worker-xyz"));
    assert!(!pub_text.contains("secret-member-abc"));

    let private_snap = project(
        &svc,
        ClusterLiveRaw::default(),
        vec![],
        Window {
            now: 1000.0,
            started: 0.0,
            seconds: 300.0,
            public: false,
            tasks_summary: false,
            leaderboards: false,
            viewer_member: Some("Ada".into()),
            admin: false,
        },
        Some(&pool),
    )
    .unwrap();
    let priv_qm = &private_snap["online"]["verifiers"]["queue_metrics"];
    assert_eq!(priv_qm["by_class"]["DONE"], 7);
    assert_eq!(priv_qm["by_worker"]["secret-worker-xyz"]["DONE"], 7);
    assert_eq!(priv_qm["by_member"]["secret-member-abc"]["DONE"], 7);
}
