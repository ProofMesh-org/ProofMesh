#[test]
fn multi_merge_env_vars_parse_validate_and_reject_weak_or_reused_secrets() {
    let valid_token = "mm-bearer-token-0123456789abcdef0123";
    let valid_key = "mm-receipt-key-fedcba98765432109876";
    let valid_fallback = "mm-fallback-key-11223344556677889900";

    // Unset leaves multi_merge disabled (None).
    let none = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        _ => None,
    })
    .unwrap();
    assert!(none.multi_merge.is_none());

    // Valid pair + fallback parses cleanly.
    let ok = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_MULTI_MERGE_TOKEN" => Some(valid_token.into()),
        "PM_MULTI_MERGE_RECEIPT_KEY" => Some(valid_key.into()),
        "PM_MULTI_MERGE_FALLBACK_RECEIPT_KEYS" => Some(format!(" {valid_fallback} , ")),
        _ => None,
    })
    .unwrap();
    let mm = ok.multi_merge.expect("multi_merge config");
    assert_eq!(mm.auth_token, valid_token);
    assert_eq!(mm.receipt_key, valid_key);
    assert_eq!(mm.fallback_receipt_keys, vec![valid_fallback.to_owned()]);

    // Partial configuration must fail closed.
    let partial = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_MULTI_MERGE_TOKEN" => Some(valid_token.into()),
        _ => None,
    });
    assert!(partial.is_err());

    // Short (< 32 chars) secrets must be rejected.
    let weak = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_MULTI_MERGE_TOKEN" => Some("too-short-token".into()),
        "PM_MULTI_MERGE_RECEIPT_KEY" => Some(valid_key.into()),
        _ => None,
    });
    assert!(weak.is_err());

    // Reusing token as receipt key must be rejected.
    let same = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_MULTI_MERGE_TOKEN" => Some(valid_token.into()),
        "PM_MULTI_MERGE_RECEIPT_KEY" => Some(valid_token.into()),
        _ => None,
    });
    assert!(same.is_err());

    // Reusing PM_VERIFY_RECEIPT_KEY as PM_MULTI_MERGE_RECEIPT_KEY must be rejected.
    let cross_reused = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_VERIFY_URL" => Some("http://127.0.0.1:8791".into()),
        "PM_VERIFY_SUBMIT_TOKEN" => Some("verify-submit-0123456789abcdef012345".into()),
        "PM_VERIFY_RECEIPT_KEY" => Some(valid_key.into()),
        "PM_VERIFY_WORKER_ID" => Some("trusted-worker-1".into()),
        "PM_MULTI_MERGE_TOKEN" => Some(valid_token.into()),
        "PM_MULTI_MERGE_RECEIPT_KEY" => Some(valid_key.into()),
        _ => None,
    });
    assert!(cross_reused.is_err());
}
