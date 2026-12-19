use super::*;
use pm_data::mock::account::MockGitHubDeviceRow;
use pm_data::MockAccountRepo;
use std::sync::atomic::{AtomicU64, Ordering};

struct FixedSecrets(AtomicU64);
impl FixedSecrets {
    fn new() -> Arc<Self> {
        Arc::new(Self(AtomicU64::new(1)))
    }
}
impl SecretGenerator for FixedSecrets {
    fn random_bytes(&self, len: usize) -> Result<Vec<u8>, DomainError> {
        let n = self.0.fetch_add(1, Ordering::Relaxed) as u8;
        Ok((0..len).map(|i| n.wrapping_add(i as u8)).collect())
    }
}

#[tokio::test]
async fn schema_migration_checksum_matches_python_and_detects_drift() {
    let repo = MockAccountRepo::new();
    let def1 = MigrationDefinition {
        version: 1,
        name: "verifier-hot-partial-indexes".into(),
        sql: "CREATE INDEX IF NOT EXISTS x ON y(z);".into(),
    };
    let def2 = MigrationDefinition {
        version: 2,
        name: "verifier-admission-tiers".into(),
        sql: "ALTER TABLE verifier_admissions DROP COLUMN IF EXISTS image;".into(),
    };
    let c1 = migration_checksum(&def1.name, &def1.sql);

    repo.seed(|s| {
        s.migrations.insert(
            0,
            RecordedMigrationRecord {
                version: 0,
                name: SCHEMA_MIGRATION_BASELINE_NAME.into(),
                applied_at: 10.0,
                checksum: "".into(),
            },
        );
        s.migrations.insert(
            1,
            RecordedMigrationRecord {
                version: 1,
                name: def1.name.clone(),
                applied_at: 11.0,
                checksum: c1.clone(),
            },
        );
        // Pre-checksum build recorded empty checksum for version 2
        s.migrations.insert(
            2,
            RecordedMigrationRecord {
                version: 2,
                name: def2.name.clone(),
                applied_at: 12.0,
                checksum: "".into(),
            },
        );
        // Future version (downgrade-compatible)
        s.migrations.insert(
            9,
            RecordedMigrationRecord {
                version: 9,
                name: "future-migration".into(),
                applied_at: 20.0,
                checksum: "deadbeef".into(),
            },
        );
    });

    let svc = SchemaMigrationService::new(repo.clone());
    let report = svc
        .verify_startup_migrations(&[def1.clone(), def2.clone()], true)
        .await
        .unwrap();
    assert!(report.baseline_recorded);
    assert_eq!(report.highest_version, 9);
    assert_eq!(report.adopted_checksums, vec![2]);
    assert_eq!(report.ahead_versions, vec![9]);
    assert!(report.missing_versions.is_empty());

    // Now tamper with def2 SQL -> must fail fast with Conflict
    let mut tampered = def2;
    tampered.sql = "ALTER TABLE verifier_admissions ADD COLUMN oops INT;".into();
    let err = svc
        .verify_startup_migrations(&[def1, tampered], true)
        .await
        .unwrap_err();
    assert!(matches!(err, DomainError::Conflict(_)));
    assert!(err.to_string().contains("version 2"));
}

#[tokio::test]
async fn prover_instances_lifecycle_matches_instances_py() {
    let repo = MockAccountRepo::new();
    let svc = ProverInstanceService::new(repo.clone(), 4).with_secrets(FixedSecrets::new());

    // Snapshot auto-creates slot 1
    let snap = svc.snapshot("Ada", true, 100.0).await.unwrap();
    assert_eq!(snap.desired_count, 1);
    assert_eq!(snap.agents.len(), 1);
    assert_eq!(snap.agents[0].status, "offline");

    // Scale to 2 slots
    let snap2 = svc
        .configure("Ada", ProverConfigureCommand::Count(2), 101.0)
        .await
        .unwrap();
    assert_eq!(snap2.desired_count, 2);
    assert_eq!(snap2.agents.len(), 2);

    // Attach slot 1
    let attached = svc
        .attach("Ada", ProverIssuer::Other("issuer_hash_1"), 1, 102.0)
        .await
        .unwrap();
    assert!(attached.token.starts_with(PROVER_SESSION_PREFIX));

    // Double attach while online -> Conflict
    let conflict = svc
        .attach("Ada", ProverIssuer::Other("issuer_hash_2"), 1, 110.0)
        .await
        .unwrap_err();
    assert!(matches!(conflict, DomainError::Conflict(_)));

    // Activity snapshot shows online + access_id
    let act = svc.snapshot("Ada", true, 115.0).await.unwrap();
    assert_eq!(act.online_count, Some(1));
    let access_id = act.agents[0].access_id.clone().unwrap();

    // Pulse succeeds while within TTL, then disconnect stops & clears session
    let session_hash = sha256_hex(&attached.token);
    let beat = svc.pulse(&session_hash, false, 120.0).await.unwrap();
    assert!(!beat.stop);
    assert!(beat.enabled);

    // Revoke with wrong access_id -> Conflict; right access_id -> OK
    assert!(matches!(
        svc.revoke("Ada", &attached.agent_id, "wrong_id", 121.0)
            .await
            .unwrap_err(),
        DomainError::Conflict(_)
    ));
    svc.revoke("Ada", &attached.agent_id, &access_id, 122.0)
        .await
        .unwrap();
    let after = svc.snapshot("Ada", false, 123.0).await.unwrap();
    assert!(!after.agents[0].enabled);
    assert_eq!(after.agents[0].status, "offline");
}

#[tokio::test]
async fn invite_redeem_trust_and_revoke_match_invites_py() {
    let repo = MockAccountRepo::new();
    let svc = InviteTokenService::new(repo.clone()).with_secrets(FixedSecrets::new());

    let created = svc
        .create_invite(
            CreateInviteInput {
                role: "planner".into(),
                roles: None,
                max_uses: 1,
                expires_hours: Some(24.0),
                note: "welcome".into(),
                created_by: Some("admin".into()),
            },
            1000.0,
        )
        .await
        .unwrap();
    assert!(created.code.starts_with(INVITE_PREFIX));
    assert!(created.invite.active);

    let redeemed = svc
        .redeem_invite(
            RedeemInviteInput {
                code: created.code.clone(),
                member_id: "Euler_1".into(),
                roles: Some(vec!["planner".into(), "verifier".into()]),
            },
            &["Reserved".into()],
            1010.0,
        )
        .await
        .unwrap();
    assert!(redeemed.ok);
    assert!(redeemed.token.starts_with(MEMBER_TOKEN_PREFIX));
    assert_eq!(redeemed.role, "planner");
    assert_eq!(redeemed.roles, vec!["draft_verifier", "planner"]);
    assert!(!redeemed.trusted_verifier);

    // Second redeem fails (exhausted)
    let exhausted = svc
        .redeem_invite(
            RedeemInviteInput {
                code: created.code,
                member_id: "Gauss".into(),
                roles: None,
            },
            &[],
            1020.0,
        )
        .await
        .unwrap_err();
    assert!(matches!(exhausted, DomainError::Forbidden(_)));

    // Promote to trusted_verifier and verify worker trust sync
    let promoted = svc
        .set_member_token_trusted(&redeemed.token_id, true, 1030.0)
        .await
        .unwrap();
    assert_eq!(promoted.roles, vec!["planner", "trusted_verifier"]);
    assert_eq!(
        repo.inspect(|s| s.worker_trusted.get("Euler_1").copied()),
        Some(true)
    );

    // Revoke token -> subsequent trust change rejected
    let revoked = svc
        .revoke_member_token(&redeemed.token_id, 1040.0)
        .await
        .unwrap();
    assert!(!revoked.active);
    assert!(matches!(
        svc.set_member_token_trusted(&redeemed.token_id, false, 1050.0)
            .await
            .unwrap_err(),
        DomainError::BadRequest(_)
    ));
}

#[tokio::test]
async fn github_oauth_flow_session_and_device_revocation() {
    let repo = MockAccountRepo::new();
    let svc = GitHubAccountService::new(repo.clone()).with_secrets(FixedSecrets::new());

    let started = svc.begin_oauth_flow("/", 500.0).await.unwrap();
    // Reconstruct what the browser returns from an independent copy of
    // the fixture. This also checks the state and PKCE verifier lengths.
    let browser = FixedSecrets::new();
    let callback_state = browser.token_urlsafe(32).unwrap();
    let expected_verifier = browser.token_urlsafe(48).unwrap();
    assert_eq!(started.state, callback_state);
    // State mismatch rejected
    assert!(matches!(
        svc.consume_oauth_flow(&callback_state, "wrong", "code123", 510.0)
            .await
            .unwrap_err(),
        DomainError::Forbidden(_)
    ));
    // Single-use consume succeeds once, second attempt fails
    let (verifier, next) = svc
        .consume_oauth_flow(&callback_state, &started.state, "code123", 510.0)
        .await
        .unwrap();
    assert_eq!(verifier, expected_verifier);
    assert_eq!(next, "/");
    assert!(matches!(
        svc.consume_oauth_flow(&callback_state, &started.state, "code123", 511.0)
            .await
            .unwrap_err(),
        DomainError::Forbidden(_)
    ));

    let bearer = svc.create_web_session(42, "ada-gh", 520.0).await.unwrap();
    assert!(bearer.starts_with(GITHUB_WEB_TOKEN_PREFIX));
    assert!(svc.logout(&bearer).await.unwrap());
    assert!(!svc.logout(&bearer).await.unwrap());

    // Device revocation fences issuer sessions and writes audit entry
    repo.seed(|s| {
        s.github_devices.insert(
            7,
            MockGitHubDeviceRow {
                id: 7,
                github_id: 42,
                name: "laptop".into(),
                role: "prover".into(),
                token_hash: "dev_hash_7".into(),
            },
        );
        s.prover_instances.insert(
            ("Ada".into(), 1),
            ProverInstanceRow {
                member_id: "Ada".into(),
                slot: 1,
                agent_id: "Ada:prover-1-aaaa".into(),
                enabled: true,
                session_hash: Some("sess_x".into()),
                issuer_hash: Some("dev_hash_7".into()),
                last_seen_at: Some(525.0),
            },
        );
    });
    svc.revoke_device(42, 7, "Ada", 530.0).await.unwrap();
    assert!(svc.list_devices(42).await.unwrap().is_empty());
    repo.inspect(|s| {
        assert!(s.prover_instances[&("Ada".into(), 1)]
            .session_hash
            .is_none());
        assert_eq!(s.github_audit.len(), 1);
        assert_eq!(s.github_audit[0].action, "revoke_device");
    });
}

/// #515 review: closed registration stays invite-only for first-time
/// members — the automatic low-tier grant never bypasses
/// PROOFMESH_OPEN_REGISTRATION=0.
#[tokio::test]
async fn closed_registration_first_join_without_invite_rejected() {
    let repo = MockAccountRepo::new();
    let github = GitHubAccountService::new(repo.clone()).with_secrets(FixedSecrets::new());
    let svc = InviteTokenService::new(repo.clone());
    let bearer = github
        .create_web_session(46, "closed-gh", 500.0)
        .await
        .unwrap();
    let err = svc
        .join_github(
            &bearer,
            GitHubJoinInput {
                member_id: "closed".into(),
                roles: vec!["prover".into()],
                code: String::new(),
            },
            false,
            &[],
            510.0,
        )
        .await
        .err()
        .expect("closed registration must reject an uninvited first-time join");
    assert!(matches!(err, DomainError::Forbidden(_)));
    repo.inspect(|s| {
        assert!(!s.github_members.contains_key(&46));
    });
}

/// #515 review: a removed member (roles stripped) stays rejected and is
/// never re-granted the default low-tier grants.
#[tokio::test]
async fn removed_member_join_is_rejected_and_never_regranted() {
    let repo = MockAccountRepo::new();
    let github = GitHubAccountService::new(repo.clone()).with_secrets(FixedSecrets::new());
    let svc = InviteTokenService::new(repo.clone());
    let bearer = github
        .create_web_session(47, "removed-gh", 500.0)
        .await
        .unwrap();
    repo.seed(|s| {
        s.github_members.insert(
            47,
            pm_domain::GitHubMemberRecord {
                github_id: 47,
                login: "removed-gh".into(),
                member_id: "removed".into(),
                roles: vec![],
                joined_at: 400.0,
                legacy_blocked: false,
            },
        );
    });
    let err = svc
        .join_github(
            &bearer,
            GitHubJoinInput {
                member_id: "removed".into(),
                roles: vec!["prover".into()],
                code: String::new(),
            },
            true,
            &[],
            510.0,
        )
        .await
        .err()
        .expect("a removed member must stay rejected");
    assert!(matches!(err, DomainError::Forbidden(_)));
    repo.inspect(|s| {
        assert_eq!(s.github_members[&47].roles, Vec::<String>::new());
    });
}

/// #515 review: an admin-demoted member re-joining with the same low-tier
/// request keeps exactly that set and does not silently regain
/// draft_verifier.
#[tokio::test]
async fn demoted_member_does_not_regain_stripped_role() {
    let repo = MockAccountRepo::new();
    let github = GitHubAccountService::new(repo.clone()).with_secrets(FixedSecrets::new());
    let svc = InviteTokenService::new(repo.clone());
    let bearer = github
        .create_web_session(48, "demoted-gh", 500.0)
        .await
        .unwrap();
    repo.seed(|s| {
        s.github_members.insert(
            48,
            pm_domain::GitHubMemberRecord {
                github_id: 48,
                login: "demoted-gh".into(),
                member_id: "demoted".into(),
                roles: vec!["prover".into()],
                joined_at: 400.0,
                legacy_blocked: false,
            },
        );
    });
    let member = svc
        .join_github(
            &bearer,
            GitHubJoinInput {
                member_id: "demoted".into(),
                roles: vec!["prover".into()],
                code: String::new(),
            },
            true,
            &[],
            510.0,
        )
        .await
        .unwrap();
    assert_eq!(member.roles, vec!["prover".to_string()]);
    repo.inspect(|s| {
        assert_eq!(s.github_members[&48].roles, vec!["prover".to_string()]);
    });
}

/// #515 review: a first-time join cannot request higher tiers directly.
#[tokio::test]
async fn first_time_high_tier_requests_are_rejected() {
    let repo = MockAccountRepo::new();
    let github = GitHubAccountService::new(repo.clone()).with_secrets(FixedSecrets::new());
    let svc = InviteTokenService::new(repo.clone());
    let bearer = github
        .create_web_session(49, "high-gh", 500.0)
        .await
        .unwrap();
    for role in ["trusted_verifier", "admin"] {
        let err = svc
            .join_github(
                &bearer,
                GitHubJoinInput {
                    member_id: "high".into(),
                    roles: vec![role.into()],
                    code: String::new(),
                },
                true,
                &[],
                510.0,
            )
            .await
            .err()
            .expect("high-tier requests must be rejected on first join");
        assert!(matches!(err, DomainError::Forbidden(_)));
    }
    repo.inspect(|s| {
        assert!(!s.github_members.contains_key(&49));
    });
}

/// #515: on an open-registration Host a first-time registration receives
/// prover + draft_verifier automatically with no invite code; the grant
/// never includes a higher tier, and re-login is idempotent.
#[tokio::test]
async fn first_join_grants_default_low_tier_without_invite() {
    let repo = MockAccountRepo::new();
    let github = GitHubAccountService::new(repo.clone()).with_secrets(FixedSecrets::new());
    let svc = InviteTokenService::new(repo.clone());
    let bearer = github
        .create_web_session(42, "ada-gh", 500.0)
        .await
        .unwrap();
    let input = || GitHubJoinInput {
        member_id: "ada".into(),
        roles: vec!["prover".into()],
        code: String::new(),
    };

    let member = svc
        .join_github(&bearer, input(), true, &[], 510.0)
        .await
        .unwrap();
    let mut granted = member.roles.clone();
    granted.sort();
    assert_eq!(
        granted,
        vec!["draft_verifier".to_string(), "prover".to_string()]
    );

    repo.inspect(|s| {
        let row = &s.github_members[&42];
        assert_eq!(row.roles.len(), 2);
        assert!(!row.roles.iter().any(|r| {
            matches!(
                r.as_str(),
                "planner" | "verifier" | "trusted_verifier" | "admin"
            )
        }));
    });

    let again = svc
        .join_github(&bearer, input(), false, &[], 520.0)
        .await
        .unwrap();
    assert_eq!(again.roles, member.roles);
    repo.inspect(|s| assert_eq!(s.github_members.len(), 1));
}

/// #515: planner keeps its invite gate even for a first-time member.
#[tokio::test]
async fn planner_request_still_requires_invite_for_new_member() {
    let repo = MockAccountRepo::new();
    let github = GitHubAccountService::new(repo.clone()).with_secrets(FixedSecrets::new());
    let svc = InviteTokenService::new(repo.clone());
    let bearer = github
        .create_web_session(43, "grace-gh", 500.0)
        .await
        .unwrap();
    match svc
        .join_github(
            &bearer,
            GitHubJoinInput {
                member_id: "grace".into(),
                roles: vec!["planner".into()],
                code: String::new(),
            },
            true,
            &[],
            510.0,
        )
        .await
    {
        Ok(_) => panic!("planner without an invite must be denied"),
        Err(err) => assert!(matches!(err, DomainError::Forbidden(_))),
    }
    repo.inspect(|s| assert!(s.github_members.is_empty()));
}

/// #515: an existing member's roles are additive, never overwritten by
/// the default grant (planner survives a later verifier request).
#[tokio::test]
async fn existing_member_roles_are_additive_not_overwritten() {
    let repo = MockAccountRepo::new();
    let github = GitHubAccountService::new(repo.clone()).with_secrets(FixedSecrets::new());
    let svc = InviteTokenService::new(repo.clone());
    let bearer = github
        .create_web_session(44, "linus-gh", 500.0)
        .await
        .unwrap();
    repo.seed(|s| {
        s.github_members.insert(
            44,
            pm_domain::GitHubMemberRecord {
                github_id: 44,
                login: "linus-gh".into(),
                member_id: "linus".into(),
                roles: vec!["planner".into()],
                joined_at: 400.0,
                legacy_blocked: false,
            },
        );
    });
    let member = svc
        .join_github(
            &bearer,
            GitHubJoinInput {
                member_id: "linus".into(),
                roles: vec!["verifier".into()],
                code: String::new(),
            },
            true,
            &[],
            510.0,
        )
        .await
        .unwrap();
    let mut granted = member.roles.clone();
    granted.sort();
    assert_eq!(
        granted,
        vec!["draft_verifier".to_string(), "planner".to_string()]
    );
}

#[tokio::test]
async fn admin_notices_maintenance_and_runtime_settings_cas() {
    let repo = MockAccountRepo::new();
    let svc = AdminControlService::new(repo.clone());

    let m = svc.set_maintenance(true, 100.0).await.unwrap();
    assert!(m.enabled);

    // Idempotent publish + conflict on mismatched reuse
    let input = PublishNoticeInput {
        publisher: "admin".into(),
        request_key: "rk-1".into(),
        body: "Scheduled pause".into(),
        audience: "agent".into(),
        level: "warning".into(),
        public: false,
        action: "pause".into(),
        task_id: None,
        starts_at: Some(200.0),
        expires_at: Some(900.0),
        deadline: None,
    };
    let mut secret_notice = input.clone();
    secret_notice.audience = "human".into();
    secret_notice.public = true;
    secret_notice.action = "inform".into();
    secret_notice.body = format!("example pm_agent_{}", "x".repeat(43));
    assert!(matches!(
        svc.publish_notice(secret_notice, 200.0).await,
        Err(DomainError::BadRequest(_))
    ));

    let n1 = svc.publish_notice(input.clone(), 200.0).await.unwrap();
    assert_eq!(n1.deadline, Some(500.0));
    let n2 = svc.publish_notice(input.clone(), 205.0).await.unwrap();
    assert_eq!(n1.id, n2.id);

    // Cannot revoke non-inform notice
    assert!(matches!(
        svc.revoke_notice(n1.id, "admin", 210.0).await.unwrap_err(),
        DomainError::BadRequest(_)
    ));
}
