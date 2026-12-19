use super::*;
use pm_data::mock::account::{MockGitHubDeviceRow, MockGitHubSessionRow};
use pm_data::MockAccountRepo;
use pm_domain::GitHubMemberRecord;

// -------------------------------------------------------------------------
// Golden vectors. The first two are verbatim from the cross-repo contract
// ProofMesh-client/contract/device-token-vectors.json (computed by Python
// json.dumps + hmac). The remaining four pin the serialization corners the
// contract file does not cover: non-BMP surrogate pairs, quote/backslash/
// tab/é escaping, C0 control escaping, and the empty name.
// -------------------------------------------------------------------------

#[test]
fn enrollment_token_matches_python_golden_vectors() {
    // contract/device-token-vectors.json vectors[0]
    assert_eq!(
        enrollment_token("pm_setup_test", "prover", "laptop"),
        "pm_device_-eIdfUYPEaP5PVKkAuXeY-kPdo0EGNhRDxKDn6Z8gF8"
    );
    // contract/device-token-vectors.json vectors[1]
    assert_eq!(
        enrollment_token("pm_setup_test", "draft_verifier", "gpu-box"),
        "pm_device_DVKYNsgvmUlSV-QggTQIg-Ap16xxLmFYMsjh4h-n2Bc"
    );
    // Non-BMP device name: Python escapes it as a UTF-16 surrogate pair.
    assert_eq!(
        enrollment_token("pm_setup_测试密钥abc", "prover", "中文设备🐟"),
        "pm_device_EcBVWAQNoaIvw8rYnF_Yfs157BXs2gIjldPPE2qJHhA"
    );
    // Quote/backslash/tab/latin-1 escaping (lowercase \u00e9).
    assert_eq!(
        enrollment_token("pm_setup_test", "prover", "a\"b\\c\tdé"),
        "pm_device_AjkhTRIE628UHRtUEqxzM24ahnUdXiwQv1uIiQdSnME"
    );
    // C0 control escaping (\n short form, \u0000 for NUL).
    assert_eq!(
        enrollment_token("pm_setup_test", "planner", "x\ny\u{0}z"),
        "pm_device_KeFR8GkC8zUPIb3lCPL8e9hvTF5AnWZ1FEcNJn3izGY"
    );
    // Empty name.
    assert_eq!(
        enrollment_token("pm_setup_test", "prover", ""),
        "pm_device_bv_e0WpeNsn8IWEkfxeQGKwwDFGpCujC9TBmu5QIQP4"
    );
}

#[test]
fn py_dumps_matches_python_json_dumps_contexts() {
    assert_eq!(
        py_dumps_string_list(&["proofmesh-device-v1", "prover", "中文设备🐟"]),
        "[\"proofmesh-device-v1\", \"prover\", \"\\u4e2d\\u6587\\u8bbe\\u5907\\ud83d\\udc1f\"]"
    );
    assert_eq!(
        py_dumps_string_list(&["proofmesh-device-v1", "prover", "a\"b\\c\tdé"]),
        "[\"proofmesh-device-v1\", \"prover\", \"a\\\"b\\\\c\\td\\u00e9\"]"
    );
    assert_eq!(
        py_dumps_string_list(&["proofmesh-device-v1", "planner", "x\ny\u{0}z"]),
        "[\"proofmesh-device-v1\", \"planner\", \"x\\ny\\u0000z\"]"
    );
    assert_eq!(
        py_dumps_string_list(&["proofmesh-device-v1", "prover", ""]),
        "[\"proofmesh-device-v1\", \"prover\", \"\"]"
    );
}

#[test]
fn device_unicode_matches_python_boundaries() {
    assert_eq!(
        py_dumps_string_list(&["\u{ffff}\u{10000}"]),
        r#"["\uffff\ud800\udc00"]"#
    );
    assert!(printable_name("设备 📦"));
    for name in [
        "x\u{7f}",
        "x\u{ffff}",
        "x\u{200b}",
        "x\u{a0}",
        "x\n",
        "x\u{e000}",
    ] {
        assert!(!printable_name(name));
    }
}

#[test]
fn client_rejects_redirects_and_oversized_responses() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let client = GitHubDeviceHttpClient::new("test").unwrap();
    for redirect in [true, false] {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", server.local_addr().unwrap());
        let target = url.clone();
        let worker = std::thread::spawn(move || {
            let (mut conn, _) = server.accept().unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut buf = [0; 4096];
            let n = conn.read(&mut buf).unwrap();
            assert!(n > 0);
            if redirect {
                write!(conn,"HTTP/1.1 307 Temporary Redirect\r\nLocation: {target}next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                drop(conn);
                server.set_nonblocking(true).unwrap();
                std::thread::sleep(Duration::from_millis(200));
                assert!(server.accept().is_err());
            } else {
                // Valid JSON without a declared length, beyond the streaming limit.
                let body = serde_json::to_string(&"X".repeat(65536)).unwrap();
                write!(conn, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{body}").unwrap();
            }
        });
        let result = runtime.block_on(client.post_form(&url, &[("client_id", "test")]));
        worker.join().unwrap();
        assert_eq!(result, Err(GitHubApiError::Unavailable));
    }
}

#[test]
fn available_roles_mirrors_python_set_algebra() {
    let roles = |grants: &[&str]| -> Vec<String> {
        available_roles(&grants.iter().map(|g| g.to_string()).collect::<Vec<_>>())
    };
    assert_eq!(roles(&[]), Vec::<String>::new());
    assert_eq!(roles(&["prover"]), vec!["prover"]);
    assert_eq!(roles(&["planner"]), vec!["planner", "prover"]);
    // admin triggers every branch: planner+prover, draft_verifier, trusted_verifier.
    assert_eq!(
        roles(&["admin"]),
        vec!["draft_verifier", "planner", "prover", "trusted_verifier"]
    );
    // verifier alone grants only draft_verifier; a trusted_verifier grant
    // passes through the intersection untouched (only admin *adds* it).
    assert_eq!(roles(&["verifier"]), vec!["draft_verifier"]);
    assert_eq!(
        roles(&["trusted_verifier"]),
        vec!["draft_verifier", "trusted_verifier"]
    );
    assert_eq!(
        roles(&["admin", "verifier"]),
        vec!["draft_verifier", "planner", "prover", "trusted_verifier"]
    );
    assert_eq!(
        roles(&["prover", "draft_verifier"]),
        vec!["draft_verifier", "prover"]
    );
    // Unknown grants never leak into the output.
    assert_eq!(roles(&["bogus"]), Vec::<String>::new());
}

// -------------------------------------------------------------------------
// Mock GitHub device API + deterministic secrets
// -------------------------------------------------------------------------

struct MockGitHubApi {
    code: Result<GitHubDeviceCode, GitHubApiError>,
    exchanges: Mutex<VecDeque<GitHubTokenExchange>>,
    profile: Result<GitHubProfile, GitHubApiError>,
    exchanged: Mutex<Vec<String>>,
}

impl Default for MockGitHubApi {
    fn default() -> Self {
        Self {
            code: Ok(GitHubDeviceCode {
                device_code: String::new(),
                user_code: String::new(),
                expires_in: 0,
                interval: 0,
            }),
            exchanges: Mutex::new(VecDeque::new()),
            profile: Ok(GitHubProfile {
                id: 0,
                login: String::new(),
            }),
            exchanged: Mutex::new(Vec::new()),
        }
    }
}

impl MockGitHubApi {
    fn approved() -> Self {
        Self {
            code: Ok(GitHubDeviceCode {
                device_code: "dev-code".into(),
                user_code: "ABCD-1234".into(),
                expires_in: 900,
                interval: 5,
            }),
            exchanges: Mutex::new(VecDeque::new()),
            profile: Ok(GitHubProfile {
                id: 42,
                login: "octo".into(),
            }),
            exchanged: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl GitHubDeviceApi for MockGitHubApi {
    async fn device_code(&self) -> Result<GitHubDeviceCode, GitHubApiError> {
        self.code.clone()
    }
    async fn exchange(&self, device_code: &str) -> Result<GitHubTokenExchange, GitHubApiError> {
        self.exchanged.lock().unwrap().push(device_code.to_string());
        Ok(self
            .exchanges
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(GitHubTokenExchange::Denied))
    }
    async fn profile(&self, _access_token: &str) -> Result<GitHubProfile, GitHubApiError> {
        self.profile.clone()
    }
}

/// Deterministic setup tokens so tests can derive expected enrollment values.
struct FixedSecretGenerator;
impl SecretGenerator for FixedSecretGenerator {
    fn random_bytes(&self, len: usize) -> Result<Vec<u8>, DomainError> {
        Ok(vec![7u8; len])
    }
}

fn setup_bearer() -> String {
    format!(
        "{GITHUB_SETUP_TOKEN_PREFIX}{}",
        base64url_no_pad(&[7u8; 32])
    )
}

fn seeded_repo(roles: &[&str]) -> MockAccountRepo {
    let repo = MockAccountRepo::new();
    repo.seed(|s| {
        s.github_members.insert(
            42,
            GitHubMemberRecord {
                github_id: 42,
                login: "octo".into(),
                member_id: "Ada".into(),
                roles: roles.iter().map(|r| r.to_string()).collect(),
                joined_at: 0.0,
                legacy_blocked: false,
            },
        );
    });
    repo
}

fn prover_repo() -> MockAccountRepo {
    seeded_repo(&["prover"])
}

fn service(
    repo: MockAccountRepo,
    github: MockGitHubApi,
) -> GitHubDeviceFlowService<MockAccountRepo> {
    GitHubDeviceFlowService::new(repo, Arc::new(github))
        .with_secrets(Arc::new(FixedSecretGenerator))
}

fn seed_session(
    repo: &MockAccountRepo,
    bearer: &str,
    github_id: i64,
    login: &str,
    expires_at: f64,
) {
    repo.seed(|s| {
        s.github_sessions.insert(
            sha256_hex(bearer),
            MockGitHubSessionRow {
                session_hash: sha256_hex(bearer),
                github_id,
                login: login.to_string(),
                expires_at,
            },
        );
    });
}

fn activate_spec(role: &str, name: &str) -> DeviceActivateSpec {
    DeviceActivateSpec {
        role: role.to_string(),
        name: name.to_string(),
    }
}

use std::collections::VecDeque;
use std::sync::Mutex;

// -------------------------------------------------------------------------
// device/start
// -------------------------------------------------------------------------

#[tokio::test]
async fn device_start_proxies_github_and_maps_errors() {
    let svc = service(prover_repo(), MockGitHubApi::approved());
    let outcome = svc.device_start().await.expect("start");
    assert_eq!(outcome.device_code, "dev-code");
    assert_eq!(outcome.user_code, "ABCD-1234");
    assert_eq!(outcome.expires_in, 900);
    assert_eq!(outcome.interval, 5);

    let disabled = service(
        prover_repo(),
        MockGitHubApi {
            code: Err(GitHubApiError::DeviceFlowDisabled),
            ..Default::default()
        },
    );
    let err = disabled.device_start().await.unwrap_err();
    assert!(matches!(err, DomainError::BadRequest(_)));
    assert_eq!(err.to_string(), "Enable Device Flow in the Host GitHub App");

    let down = service(
        prover_repo(),
        MockGitHubApi {
            code: Err(GitHubApiError::Unavailable),
            ..Default::default()
        },
    );
    assert!(matches!(
        down.device_start().await.unwrap_err(),
        DomainError::ServiceUnavailable(_)
    ));
}

// -------------------------------------------------------------------------
// device/poll
// -------------------------------------------------------------------------

#[tokio::test]
async fn device_poll_passes_pending_and_slow_down_through() {
    let github = MockGitHubApi::approved();
    github
        .exchanges
        .lock()
        .unwrap()
        .push_back(GitHubTokenExchange::Pending);
    let svc = service(prover_repo(), github);
    assert_eq!(
        svc.device_poll("dev-code", 1000.0).await.expect("poll"),
        DevicePollOutcome::Pending
    );

    let github = MockGitHubApi::approved();
    github
        .exchanges
        .lock()
        .unwrap()
        .push_back(GitHubTokenExchange::SlowDown);
    let svc = service(prover_repo(), github);
    assert_eq!(
        svc.device_poll("dev-code", 1000.0).await.expect("poll"),
        DevicePollOutcome::SlowDown
    );
}

#[tokio::test]
async fn device_poll_denied_maps_to_forbidden() {
    let svc = service(prover_repo(), MockGitHubApi::approved());
    let err = svc.device_poll("dev-code", 1000.0).await.unwrap_err();
    assert!(matches!(err, DomainError::Forbidden(_)));
    assert_eq!(err.to_string(), "GitHub authorization expired or denied");
}

#[tokio::test]
async fn device_poll_approved_issues_setup_session() {
    let repo = prover_repo();
    let github = MockGitHubApi::approved();
    github
        .exchanges
        .lock()
        .unwrap()
        .push_back(GitHubTokenExchange::Token("gh-token".into()));
    let svc = service(repo.clone(), github);
    let outcome = svc.device_poll("dev-code", 1000.0).await.expect("poll");
    let DevicePollOutcome::Approved {
        setup_token,
        device_token_version,
    } = outcome
    else {
        panic!("expected approved, got {outcome:?}");
    };
    assert!(setup_token.starts_with(GITHUB_SETUP_TOKEN_PREFIX));
    assert_eq!(device_token_version, GITHUB_DEVICE_TOKEN_VERSION);
    // Session stored under the digest only, expiring at now + 900.
    let stored = repo
        .inspect(|s| s.github_sessions.get(&sha256_hex(&setup_token)).cloned())
        .expect("session row");
    assert_eq!(stored.github_id, 42);
    assert_eq!(stored.login, "octo");
    assert!((stored.expires_at - 1900.0).abs() < 1e-9);
    // Plaintext setup token never lands in storage.
    assert!(!repo.inspect(|s| s.github_sessions.contains_key(&setup_token)));
}

#[tokio::test]
async fn device_poll_rejects_bad_codes_and_profiles() {
    let svc = service(prover_repo(), MockGitHubApi::approved());
    let long = "x".repeat(513);
    for bad in ["", "   ", long.as_str()] {
        let err = svc.device_poll(bad, 1000.0).await.unwrap_err();
        assert!(matches!(err, DomainError::BadRequest(_)), "{bad:?}");
        assert_eq!(err.to_string(), "invalid device_code (maximum 512 bytes)");
    }
    let mut github = MockGitHubApi::approved();
    github
        .exchanges
        .lock()
        .unwrap()
        .push_back(GitHubTokenExchange::Token("t".into()));
    github.profile = Err(GitHubApiError::InvalidProfile);
    let svc = service(prover_repo(), github);
    let err = svc.device_poll("dev-code", 1000.0).await.unwrap_err();
    assert!(matches!(err, DomainError::Forbidden(_)));
    assert_eq!(err.to_string(), "invalid GitHub profile");
}

// -------------------------------------------------------------------------
// device/activate
// -------------------------------------------------------------------------

#[tokio::test]
async fn device_activate_enrolls_and_is_single_use() {
    let repo = prover_repo();
    let svc = service(repo.clone(), MockGitHubApi::approved());
    let bearer = setup_bearer();
    seed_session(&repo, &bearer, 42, "octo", 2000.0);
    let issued = svc
        .activate_devices(&bearer, &[activate_spec("prover", "laptop")], 1500.0)
        .await
        .expect("activate");
    let entry = issued.get("prover").expect("issued prover");
    // Token equals the client-side derivation (golden formula).
    assert_eq!(entry.token, enrollment_token(&bearer, "prover", "laptop"));
    assert_eq!(entry.member_id, "Ada");
    assert_eq!(entry.role, "prover");
    // Storage holds the digest only.
    let rows = repo.inspect(|s| s.github_devices.values().cloned().collect::<Vec<_>>());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].token_hash, sha256_hex(&entry.token));
    assert_ne!(rows[0].token_hash, entry.token);
    // Audit recorded authorize_device.
    let audits = repo.inspect(|s| s.github_audit.clone());
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].action, "authorize_device");
    assert_eq!(audits[0].actor, "Ada");
    // Setup session deleted (single use).
    assert!(repo.inspect(|s| s.github_sessions.is_empty()));
    // Second activate with the same bearer fails closed.
    let err = svc
        .activate_devices(&bearer, &[activate_spec("prover", "laptop")], 1501.0)
        .await
        .unwrap_err();
    assert!(matches!(err, DomainError::Forbidden(_)));
}

#[tokio::test]
async fn device_activate_gates_bad_bearers_counts_and_roles() {
    let repo = prover_repo();
    let svc = service(repo.clone(), MockGitHubApi::approved());
    let bearer = setup_bearer();
    seed_session(&repo, &bearer, 42, "octo", 2000.0);

    // Wrong prefix → 403 before anything else.
    let err = svc
        .activate_devices("pm_web_x", &[activate_spec("prover", "laptop")], 1500.0)
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "device sign-in required");
    // Count gate.
    for count in [0usize, 4] {
        let specs: Vec<_> = (0..count)
            .map(|i| activate_spec("prover", &format!("d{i}")))
            .collect();
        let err = svc
            .activate_devices(&bearer, &specs, 1500.0)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "select one to three device roles");
    }
    // Role not granted (member has only "prover").
    let err = svc
        .activate_devices(&bearer, &[activate_spec("planner", "laptop")], 1500.0)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "team membership does not grant the selected role"
    );
    // Duplicate role.
    let err = svc
        .activate_devices(
            &bearer,
            &[activate_spec("prover", "a"), activate_spec("prover", "b")],
            1500.0,
        )
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "duplicate device role");
    // Name shape.
    let long = "x".repeat(129);
    for bad in ["", "  ", long.as_str()] {
        let err = svc
            .activate_devices(&bearer, &[activate_spec("prover", bad)], 1500.0)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "invalid device name (maximum 128 bytes)");
    }
    // Non-printable name → 403 (Python isprintable failure).
    let err = svc
        .activate_devices(&bearer, &[activate_spec("prover", "bad\u{7}name")], 1500.0)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "team membership does not grant the selected role"
    );
    // No writes happened for any rejected request.
    assert!(repo.inspect(|s| s.github_devices.is_empty()));
    // Session still alive (no rejection consumed it).
    assert!(!repo.inspect(|s| s.github_sessions.is_empty()));
}

#[tokio::test]
async fn device_activate_missing_or_unbound_session_is_role_gate_403() {
    // No session at all.
    let repo = prover_repo();
    let svc = service(repo.clone(), MockGitHubApi::approved());
    let err = svc
        .activate_devices(
            &setup_bearer(),
            &[activate_spec("prover", "laptop")],
            1000.0,
        )
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "team membership does not grant the selected role"
    );

    // Session without a member row (unbound GitHub user).
    let repo = prover_repo();
    let bearer = setup_bearer();
    seed_session(&repo, &bearer, 99, "stranger", 2000.0);
    let svc = service(repo, MockGitHubApi::approved());
    let err = svc
        .activate_devices(&bearer, &[activate_spec("prover", "laptop")], 1000.0)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "team membership does not grant the selected role"
    );
}

#[tokio::test]
async fn device_activate_verifier_exclusion_and_replacement_release() {
    let repo = seeded_repo(&["admin"]);
    let bearer = setup_bearer();
    seed_session(&repo, &bearer, 42, "octo", 2000.0);
    // Pre-existing opposite verifier device for the same name, plus an
    // instance bound to its token (must be fenced on replacement).
    let old_token = enrollment_token(&bearer, "trusted_verifier", "gpu");
    repo.seed(|s| {
        s.github_devices.insert(
            1,
            MockGitHubDeviceRow {
                id: 1,
                github_id: 42,
                name: "gpu".into(),
                role: "trusted_verifier".into(),
                token_hash: sha256_hex(&old_token),
            },
        );
        s.prover_instances.insert(
            ("Ada".to_string(), 1),
            pm_domain::ProverInstanceRow {
                member_id: "Ada".into(),
                slot: 1,
                agent_id: "Ada:prover-1-abcd".into(),
                enabled: true,
                session_hash: Some("inst-session".into()),
                issuer_hash: Some(sha256_hex(&old_token)),
                last_seen_at: Some(10.0),
            },
        );
    });
    let svc = service(repo.clone(), MockGitHubApi::approved());
    // Enroll trusted_verifier on "gpu": the old trusted_verifier token is
    // replaced in place (same row id) and its instance is fenced.
    svc.activate_devices(&bearer, &[activate_spec("trusted_verifier", "gpu")], 1500.0)
        .await
        .expect("activate");
    let devices = repo.inspect(|s| s.github_devices.values().cloned().collect::<Vec<_>>());
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].role, "trusted_verifier");
    assert_eq!(devices[0].id, 1, "replacement keeps the device row id");
    let instance = repo.inspect(|s| s.prover_instances[&("Ada".to_string(), 1)].clone());
    assert_eq!(instance.issuer_hash, None);
    assert_eq!(instance.session_hash, None);
    assert!(repo
        .inspect(|s| s.released_agents.clone())
        .contains(&"Ada:prover-1-abcd".to_string()));
}

#[tokio::test]
async fn device_activate_deletes_opposite_verifier_device() {
    let repo = seeded_repo(&["admin"]);
    let bearer = setup_bearer();
    seed_session(&repo, &bearer, 42, "octo", 2000.0);
    // Opposite verifier device for the same name exists.
    repo.seed(|s| {
        s.github_devices.insert(
            7,
            MockGitHubDeviceRow {
                id: 7,
                github_id: 42,
                name: "gpu".into(),
                role: "draft_verifier".into(),
                token_hash: "old-draft".into(),
            },
        );
    });
    let svc = service(repo.clone(), MockGitHubApi::approved());
    svc.activate_devices(&bearer, &[activate_spec("trusted_verifier", "gpu")], 1500.0)
        .await
        .expect("activate");
    let devices = repo.inspect(|s| s.github_devices.values().cloned().collect::<Vec<_>>());
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].role, "trusted_verifier");
}

#[tokio::test]
async fn device_activate_rejects_two_verifier_roles_in_one_call() {
    let repo = seeded_repo(&["admin"]);
    let bearer = setup_bearer();
    seed_session(&repo, &bearer, 42, "octo", 2000.0);
    let svc = service(repo, MockGitHubApi::approved());
    let err = svc
        .activate_devices(
            &bearer,
            &[
                activate_spec("trusted_verifier", "gpu"),
                activate_spec("draft_verifier", "cpu"),
            ],
            1500.0,
        )
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "duplicate device role");
}

// -------------------------------------------------------------------------
// account read + device identity
// -------------------------------------------------------------------------

#[tokio::test]
async fn account_revoke_is_web_only_and_scoped_to_the_owner() {
    use serde_json::json;
    let repo = prover_repo();
    let svc = service(repo.clone(), MockGitHubApi::approved());
    for token in ["pm_web_test", "pm_setup_test"] {
        seed_session(&repo, token, 42, "octo", 2000.);
    }
    repo.create_github_device(42, "desk", "prover", "hash")
        .await
        .unwrap();
    repo.create_github_device(43, "other", "prover", "other")
        .await
        .unwrap();
    for body in [
        json!({"revoke_device":false}),
        json!({"revoke_device":1.5}),
        json!({"revoke_device":1,"token":"x"}),
    ] {
        assert!(matches!(
            svc.account("pm_web_test", body, 100.).await,
            Err(DomainError::BadRequest(_))
        ));
    }
    let revoke = json!({"revoke_device":1});
    assert!(svc
        .account("pm_setup_test", revoke.clone(), 100.)
        .await
        .is_err());
    assert!(matches!(
        svc.account("pm_web_test", json!({"revoke_device":2}), 100.)
            .await,
        Err(DomainError::NotFound(_))
    ));
    assert!(svc.device_identity("hash").await.unwrap().is_some());
    assert!(svc
        .account("pm_web_test", revoke, 100.)
        .await
        .unwrap()
        .devices
        .is_empty());
    assert!(svc.device_identity("hash").await.unwrap().is_none());
    repo.inspect(|s| {
        assert_eq!(s.github_audit.len(), 1);
        assert!(s.github_devices.contains_key(&2));
    });
}

#[tokio::test]
async fn account_migration_rechecks_deadline_and_preserves_failed_request() {
    use serde_json::json;
    let repo = MockAccountRepo::new();
    seed_session(&repo, "pm_setup_test", 42, "octo", 2000.);
    let svc = service(repo.clone(), MockGitHubApi::approved()).with_account_config(
        BTreeMap::from([
            (
                sha256_hex("legacy"),
                ("Ada".into(), vec!["trusted_verifier".into()]),
            ),
            (
                sha256_hex("privileged"),
                ("Root".into(), vec!["admin".into()]),
            ),
        ]),
        90.,
    );
    for token in ["privileged", "unknown"] {
        assert!(matches!(
            svc.account("pm_setup_test", json!({"token":token}), 100.)
                .await,
            Err(DomainError::Forbidden(_))
        ));
    }
    let result = svc
        .account("pm_setup_test", json!({"token":"legacy"}), 100.)
        .await
        .unwrap();
    assert_eq!(result.pending.as_deref(), Some("Ada"));
    let view = svc.manage("Admin", "", json!({}), 100.).await.unwrap();
    let request = &view["requests"][0];
    assert_eq!(request["roles"], r#"["draft_verifier"]"#);
    assert!(request.get("credential_hash").is_none());
    repo.seed(|s| s.github_legacy_deadline = Some(101.));
    let review =
        |action: &str| json!({"action":action,"github_id":42,"request_id":request["request_id"]});
    assert!(matches!(
        svc.manage("Admin", "", review("approve"), 101.).await,
        Err(DomainError::Forbidden(_))
    ));
    assert_eq!(
        svc.manage("Admin", "", review("reject"), 102.)
            .await
            .unwrap()["requests"],
        json!([])
    );
}

#[tokio::test]
async fn account_read_returns_session_view() {
    let repo = prover_repo();
    let bearer = setup_bearer();
    seed_session(&repo, &bearer, 42, "octo", 2000.0);
    repo.seed(|s| {
        s.github_requests.insert(42, "Pending".into());
        s.github_devices.insert(
            3,
            MockGitHubDeviceRow {
                id: 3,
                github_id: 42,
                name: "laptop".into(),
                role: "prover".into(),
                token_hash: "h".into(),
            },
        );
    });
    let svc = service(repo, MockGitHubApi::approved());
    let account = svc.account_read(&bearer, 1500.0).await.expect("read");
    assert_eq!(account.github_id, 42);
    assert_eq!(account.login, "octo");
    assert_eq!(account.member_id.as_deref(), Some("Ada"));
    assert_eq!(account.roles, vec!["prover"]);
    assert_eq!(account.pending.as_deref(), Some("Pending"));
    assert_eq!(account.devices.len(), 1);
}

#[tokio::test]
async fn account_read_expired_and_removed_membership() {
    let repo = prover_repo();
    let svc = service(repo.clone(), MockGitHubApi::approved());
    // Unknown bearer.
    let err = svc.account_read(&setup_bearer(), 1500.0).await.unwrap_err();
    assert_eq!(err.to_string(), "GitHub session expired");
    // Expired session row.
    let bearer = setup_bearer();
    seed_session(&repo, &bearer, 42, "octo", 1000.0);
    let err = svc.account_read(&bearer, 1500.0).await.unwrap_err();
    assert_eq!(err.to_string(), "GitHub session expired");
    // Member with empty roles.
    let bearer2 = format!("{bearer}x");
    repo.seed(|s| {
        s.github_members.insert(
            43,
            GitHubMemberRecord {
                github_id: 43,
                login: "ex".into(),
                member_id: "Ex".into(),
                roles: Vec::new(),
                joined_at: 0.0,
                legacy_blocked: false,
            },
        );
        s.github_sessions.insert(
            sha256_hex(&bearer2),
            MockGitHubSessionRow {
                session_hash: sha256_hex(&bearer2),
                github_id: 43,
                login: "ex".into(),
                expires_at: 2000.0,
            },
        );
    });
    let err = svc.account_read(&bearer2, 1500.0).await.unwrap_err();
    assert_eq!(err.to_string(), "team membership was removed");
}

#[tokio::test]
async fn account_read_unbound_member_is_allowed() {
    let repo = prover_repo();
    let bearer = setup_bearer();
    seed_session(&repo, &bearer, 99, "stranger", 2000.0);
    let svc = service(repo, MockGitHubApi::approved());
    let account = svc.account_read(&bearer, 1500.0).await.expect("read");
    assert_eq!(account.member_id, None);
    assert_eq!(account.pending, None);
    assert!(account.devices.is_empty());
}

#[tokio::test]
async fn device_identity_checks_current_grants() {
    let repo = prover_repo();
    let token = enrollment_token("pm_setup_x", "prover", "laptop");
    repo.seed(|s| {
        s.github_devices.insert(
            5,
            MockGitHubDeviceRow {
                id: 5,
                github_id: 42,
                name: "laptop".into(),
                role: "prover".into(),
                token_hash: sha256_hex(&token),
            },
        );
    });
    let svc = service(repo.clone(), MockGitHubApi::approved());
    let identity = svc
        .device_identity(&sha256_hex(&token))
        .await
        .expect("identity");
    assert_eq!(identity, Some(("prover".to_string(), "Ada".to_string())));
    // Unknown hash.
    assert_eq!(
        svc.device_identity(&sha256_hex("nope"))
            .await
            .expect("identity"),
        None
    );
    // Role removed from the member's grants → device stops authenticating.
    repo.seed(|s| {
        s.github_members.insert(
            42,
            GitHubMemberRecord {
                github_id: 42,
                login: "octo".into(),
                member_id: "Ada".into(),
                roles: vec!["draft_verifier".to_string()],
                joined_at: 0.0,
                legacy_blocked: false,
            },
        );
    });
    assert_eq!(
        svc.device_identity(&sha256_hex(&token))
            .await
            .expect("identity"),
        None
    );
}
