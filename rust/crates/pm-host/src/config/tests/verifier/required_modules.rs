#[test]
fn required_modules_configuration_is_validated_and_scoped() {
    let base = BTreeMap::from([
        ("PROOFMESH_DATABASE_URL", "postgres://localhost/unused"),
        ("PM_VERIFY_URL", "http://127.0.0.1:8791"),
        (
            "PM_VERIFY_SUBMIT_TOKEN",
            "submit-secret-0123456789abcdef012345",
        ),
        (
            "PM_VERIFY_RECEIPT_KEY",
            "receipt-secret-0123456789abcdef01234",
        ),
        ("PM_VERIFY_WORKER_ID", "worker-1"),
    ]);
    let parse = |values: &BTreeMap<&str, &str>| {
        HostConfig::from_lookup(|key| values.get(key).map(|v| (*v).to_owned()))
    };
    assert!(parse(&base)
        .unwrap()
        .external_verifier
        .unwrap()
        .trusted
        .unwrap()
        .required_modules
        .is_empty());
    let mut values = base.clone();
    values.insert("PM_VERIFY_REQUIRED_MODULES", "Lib.B, Lib.A");
    assert_eq!(
        parse(&values)
            .unwrap()
            .external_verifier
            .unwrap()
            .trusted
            .unwrap()
            .required_modules,
        BTreeSet::from(["Lib.A".to_owned(), "Lib.B".to_owned()])
    );
    for raw in [
        "Lib.A,",
        "Lib.A,,Lib.B",
        "Lib.A,Lib.A",
        "Lib.A\nimport Evil",
        "Lib..A",
        "../Bad",
    ] {
        values.insert("PM_VERIFY_REQUIRED_MODULES", raw);
        assert!(parse(&values).is_err(), "{raw}");
    }
    values.insert("PM_VERIFY_REQUIRED_MODULES", "Lib.A");
    let too_many = (0..129)
        .map(|n| format!("Lib.M{n}"))
        .collect::<Vec<_>>()
        .join(",");
    let too_long = " ".repeat(8193);
    for raw in [too_many.as_str(), too_long.as_str()] {
        values.insert("PM_VERIFY_REQUIRED_MODULES", raw);
        assert!(parse(&values).is_err());
    }
    values.insert("PM_VERIFY_REQUIRED_MODULES", "Lib.A");
    let root = std::env::temp_dir();
    let with_plans = |required: bool| {
        HostConfig::from_lookup(|key| match key {
            "PM_VERIFY_PLANS" => Some(root.join("plans").to_string_lossy().into_owned()),
            "PM_VERIFY_LEAN_BIN" => Some(root.join("lean").to_string_lossy().into_owned()),
            "PM_VERIFY_LEAN_DIR" => Some(root.join("project").to_string_lossy().into_owned()),
            "PM_VERIFY_LEAN_TOOLCHAIN" => Some("leanprover/lean4:v4.36.0".into()),
            "PM_VERIFY_LAKE_MANIFEST_SHA256" => Some("a".repeat(64)),
            "PM_VERIFY_PROJECT_REVISION" => Some("b".repeat(40)),
            "PM_VERIFY_REQUIRED_MODULES" if required => Some("Lib.A".into()),
            _ => base.get(key).map(|v| (*v).to_owned()),
        })
    };
    assert!(with_plans(false).is_ok());
    assert!(with_plans(true).is_err());
    values.insert("PM_VERIFY_CAPABILITY", "lean4:l1-glue");
    assert!(parse(&values).is_err());
    assert!(parse(&BTreeMap::from([
        ("PROOFMESH_DATABASE_URL", "postgres://localhost/unused"),
        ("PM_VERIFY_REQUIRED_MODULES", "Lib.A"),
    ]))
    .is_err());
}
