use super::*;

#[test]
fn member_tokens_accept_three_tier_role_aliases() {
    let cfg = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".to_owned()),
        "PROOFMESH_RUST_MEMBER_TOKENS" => {
            Some("Ada:k-ada:member;Grace:k-grace:maintainer;Ops:k-ops:admin".to_owned())
        }
        _ => None,
    })
    .unwrap();
    assert_eq!(cfg.member_tokens.len(), 3);
    assert_eq!(cfg.member_tokens[0].roles, vec!["member"]);
    assert_eq!(cfg.member_tokens[1].roles, vec!["maintainer"]);
    assert_eq!(cfg.member_tokens[2].roles, vec!["admin"]);
}

#[test]
fn host_config_debug_redacts_all_sensitive_values() {
    let db_secret = "pg-super-secret-password-987654";
    let host_secret = "pm-host-secret-token-abcdef";
    let member_secret_a = "pm-member-secret-alpha-111111";
    let member_secret_b = "pm-member-secret-beta-222222";
    let github_secret = "gh-app-client-secret-zzzzzz";
    let verify_submit_secret = "pm-verify-submit-secret-0123456789abcdef";
    let verify_receipt_secret = "pm-verify-receipt-secret-fedcba9876543210";
    let verify_fallback_secret = "pm-verify-fallback-secret-1122334455667788";
    let quarantine_secret = "pm-quarantine-secret-99887766554433221100";
    let multi_merge_token = "pm-multi-merge-token-1234567890abcdef1234";
    let multi_merge_receipt_key = "pm-multi-merge-receipt-key-abcdef0123456789";
    let multi_merge_fallback_key = "pm-multi-merge-fallback-key-9876543210fedcba";

    let cfg = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some(format!(
            "postgres://pm_user:{db_secret}@db.internal:5432/proofmesh"
        )),
        "PROOFMESH_CAPABILITIES" => Some("core".into()),
        "PROOFMESH_RUST_HOST_TOKEN" => Some(host_secret.into()),
        "PROOFMESH_RUST_MEMBER_TOKENS" => Some(format!(
            "Ada:{member_secret_a}:prover;Ops:{member_secret_b}:admin"
        )),
        "PROOFMESH_GITHUB_CLIENT_ID" => Some("gh-client-public-id".into()),
        "PROOFMESH_GITHUB_CLIENT_SECRET" => Some(github_secret.into()),
        "PM_VERIFY_URL" => Some("http://127.0.0.1:8791".into()),
        "PM_VERIFY_SUBMIT_TOKEN" => Some(verify_submit_secret.into()),
        "PM_VERIFY_RECEIPT_KEY" => Some(verify_receipt_secret.into()),
        "PM_VERIFY_RECEIPT_FALLBACK_KEYS" => Some(verify_fallback_secret.into()),
        "PM_VERIFY_WORKER_ID" => Some("*".into()),
        "PM_VERIFY_QUARANTINE_TOKEN" => Some(quarantine_secret.into()),
        "PM_MULTI_MERGE_TOKEN" => Some(multi_merge_token.into()),
        "PM_MULTI_MERGE_RECEIPT_KEY" => Some(multi_merge_receipt_key.into()),
        "PM_MULTI_MERGE_FALLBACK_RECEIPT_KEYS" => Some(multi_merge_fallback_key.into()),
        _ => None,
    })
    .unwrap();

    let compact = format!("{cfg:?}");
    let pretty = format!("{cfg:#?}");
    let token_dbg = format!("{:?}", cfg.member_tokens[0]);

    for rendered in [&compact, &pretty, &token_dbg] {
        for secret in [
            db_secret,
            "db.internal",
            host_secret,
            member_secret_a,
            member_secret_b,
            github_secret,
            verify_submit_secret,
            verify_receipt_secret,
            verify_fallback_secret,
            quarantine_secret,
            multi_merge_token,
            multi_merge_receipt_key,
            multi_merge_fallback_key,
        ] {
            assert!(
                !rendered.contains(secret),
                "Debug output leaked sensitive value {secret:?}: {rendered}"
            );
        }
    }

    assert!(compact.contains("[REDACTED]"));
    assert!(compact.contains("Ada"));
    assert!(compact.contains("gh-client-public-id"));
    assert!(token_dbg.contains("Ada"));
    assert!(token_dbg.contains("[REDACTED]"));
}

#[test]
fn static_token_parse_errors_never_leak_raw_secrets() {
    let raw_secret = "pmt_super_secret_should_not_appear_in_error_12345";
    for bad in [
        format!("Ada:{raw_secret}:unknown_role"),
        format!("Ada:{raw_secret}:"),
        raw_secret.to_string(),
        format!(":{raw_secret}:prover"),
    ] {
        let err = HostConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
            "PROOFMESH_RUST_MEMBER_TOKENS" => Some(bad.clone()),
            _ => None,
        })
        .unwrap_err();
        assert!(
            !err.contains(raw_secret),
            "parse_member_tokens error leaked secret: {err}"
        );
    }

    for bad_json in [
        format!(r#"{{"{raw_secret}": 123}}"#),
        format!(r#"{{"{raw_secret}": {{}}}}"#),
        format!(r#"{{"{raw_secret}": {{"member_id": "Ada"}}}}"#),
        format!(r#"{{"{raw_secret}": {{"member_id": "-bad", "roles": ["prover"]}}}}"#),
        format!(r#"{{"{raw_secret}": {{"member_id": "Ada", "roles": ["bogus"]}}}}"#),
    ] {
        let err = HostConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
            "PROOFMESH_TOKENS" => Some(bad_json.clone()),
            _ => None,
        })
        .unwrap_err();
        assert!(
            !err.contains(raw_secret),
            "parse_python_tokens error leaked secret: {err}"
        );
    }
}
