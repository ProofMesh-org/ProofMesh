use pm_data::{mock::MockContributionSession, MockRepo};
use pm_domain::{
    MemberPresenceRecord, NodeSummaryRecord, RecentCompletionRecord, RuntimeInfo, TaskRecord,
    HOST_VERSION,
};
use pm_service::{
    auth::{AuthContext, StaticMember, StaticTokenConfig},
    live::LiveService,
};

fn repo() -> MockRepo {
    MockRepo::new(RuntimeInfo {
        service: "ProofMesh".into(),
        version: HOST_VERSION.into(),
        api_mode: "headless".into(),
        database_backend: "postgresql".into(),
        backend: "lean".into(),
        verifier_mode: "remote".into(),
        public_dashboard: true,
        auth_required: true,
        github_login: true,
        endpoints: Default::default(),
    })
}

fn config() -> StaticTokenConfig {
    StaticTokenConfig {
        public_dashboard: true,
        github_login: true,
        host_token: Some("host-key".into()),
        members: [(
            "member-key".into(),
            StaticMember {
                member_id: "Ada".into(),
                roles: vec!["prover".into()],
            },
        )]
        .into(),
        ..Default::default()
    }
}

fn member(role: &str, id: &str) -> AuthContext {
    AuthContext {
        primary_role: Some(role.into()),
        roles: [role.into()].into(),
        member_id: Some(id.into()),
        ..Default::default()
    }
}

fn task(id: &str, status: &str) -> TaskRecord {
    TaskRecord {
        task_id: id.into(),
        module_name: "Conjectures.Demo.EvenSumBound".into(),
        status: status.into(),
        dispatch_enabled: true,
        ..Default::default()
    }
}

fn node(task: &str, id: &str, status: &str) -> NodeSummaryRecord {
    NodeSummaryRecord {
        task_id: task.into(),
        node_id: id.into(),
        status: status.into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn public_live_snapshot_clips_legacy_presence_fields() {
    let db = repo();
    db.seed(|s| {
        s.presence.push(MemberPresenceRecord {
            member_key: "Mallory".into(),
            role: "prover".into(),
            roles: vec!["prover".into()],
            harness: format!("{}\n{}", "h".repeat(512), "tail"),
            model_id: "m".repeat(4096),
            last_seen_at: 99.,
            last_action: "report_presence".into(),
        });
    });
    let svc = LiveService::new(db.clone(), db.clone(), &config(), Default::default());
    let live = svc
        .cluster_live(&AuthContext::default(), 100., true, Some(80.), 10.)
        .await
        .unwrap();
    let provers = live.payload["online"]["provers"]["members"]
        .as_array()
        .unwrap();
    let row = provers
        .iter()
        .find(|m| m["member"] == "Mallory")
        .expect("presence row");
    assert_eq!(row["model_id"].as_str().unwrap().chars().count(), 96);
    assert_eq!(row["harness"].as_str().unwrap().chars().count(), 64);
    assert!(!row["harness"].as_str().unwrap().contains('\n'));
    assert!(live.payload.to_string().len() < 64 * 1024);
}

#[tokio::test]
async fn snapshots_redact_secrets_before_clipping_self_reported_fields() {
    const MEMBER_SECRET: &str = "MEMBERSECRET0123456789";
    const HOST_SECRET: &str = "HOSTSECRET9876543210";
    let mut cfg = config();
    cfg.host_token = Some(HOST_SECRET.into());
    cfg.members = [(
        MEMBER_SECRET.into(),
        StaticMember {
            member_id: "Ada".into(),
            roles: vec!["prover".into()],
        },
    )]
    .into();
    let db = repo();
    db.seed(|s| {
        s.tasks.push(task("demo", "ACTIVE"));
        s.nodes.push(node("demo", "finished", "VERIFIED"));
        s.presence.push(MemberPresenceRecord {
            member_key: "Mallory".into(),
            role: "prover".into(),
            roles: vec!["prover".into()],
            harness: format!("{}{}", "h".repeat(60), MEMBER_SECRET),
            model_id: format!("{}{}", "m".repeat(90), MEMBER_SECRET),
            last_seen_at: 99.,
            last_action: format!("{}{}", "a".repeat(60), HOST_SECRET),
        });
        s.presence.push(MemberPresenceRecord {
            member_key: "Scrub".into(),
            role: "prover".into(),
            roles: vec!["prover".into()],
            harness: format!("note {}", MEMBER_SECRET),
            model_id: "gpt-ok".into(),
            last_seen_at: 99.,
            last_action: "report_presence".into(),
        });
        let mut lease = node("demo", "held", "LEASED");
        lease.claimed_by = Some("LeaseOnly:slot".into());
        lease.lease_expires_at = Some(200.);
        lease.model_id = format!("{}{}", "m".repeat(90), HOST_SECRET);
        lease.harness = Some(format!("{}{}", "h".repeat(60), HOST_SECRET));
        s.nodes.push(lease);
        s.sessions.push(MockContributionSession {
            record: RecentCompletionRecord {
                member_key: "Ada".into(),
                task_id: "demo".into(),
                node_id: "finished".into(),
                outcome: "VERIFIED".into(),
                model_id: format!("{}{}", "m".repeat(90), MEMBER_SECRET),
                harness: format!("{}{}", "h".repeat(60), HOST_SECRET),
                ..Default::default()
            },
            lease_epoch: 1,
            last_activity_at: 98.,
        });
    });
    let svc = LiveService::new(db.clone(), db.clone(), &cfg, Default::default());
    for (caller, public) in [
        (AuthContext::default(), true),
        (member("planner", "Bo"), false),
    ] {
        let snapshot = svc
            .cluster_live(&caller, 100., public, Some(80.), 10.)
            .await
            .unwrap();
        let text = snapshot.payload.to_string();
        assert!(!text.contains("MEMBER"), "secret prefix leaked: {text}");
        assert!(!text.contains("HOST"), "secret prefix leaked: {text}");
        assert!(text.contains("[redacted]"), "{text}");
    }
}

#[tokio::test]
async fn snapshots_clip_control_chars_and_multibyte_text_on_char_boundaries() {
    let db = repo();
    db.seed(|s| {
        s.presence.push(MemberPresenceRecord {
            member_key: "Mallory".into(),
            role: "prover".into(),
            roles: vec!["prover".into()],
            harness: format!("\u{0}{}\n", "é".repeat(80)),
            model_id: "模".repeat(40),
            last_seen_at: 99.,
            last_action: format!("a\u{7}b\n{}", "z".repeat(120)),
        });
    });
    let svc = LiveService::new(db.clone(), db.clone(), &config(), Default::default());
    for (caller, public) in [
        (AuthContext::default(), true),
        (member("planner", "Bo"), false),
    ] {
        let snapshot = svc
            .cluster_live(&caller, 100., public, Some(80.), 10.)
            .await
            .unwrap();
        let row = snapshot.payload["online"]["provers"]["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["member"] == "Mallory")
            .expect("presence row");
        let harness = row["harness"].as_str().unwrap();
        assert_eq!(harness, "é".repeat(32));
        assert_eq!(harness.len(), 64);
        let model_id = row["model_id"].as_str().unwrap();
        assert_eq!(model_id, "模".repeat(32));
        assert_eq!(model_id.len(), 96);
        let last_action = row["last_action"].as_str().unwrap();
        assert_eq!(last_action.len(), 64);
        assert!(!last_action.chars().any(char::is_control));
        assert!(last_action.starts_with("abz"));
    }
}
