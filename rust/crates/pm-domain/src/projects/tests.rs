use super::*;

#[test]
fn canonical_protocol_identifier_accepts_and_rejects_shared_vectors() {
    for valid in [
        "alpha",
        "lab725:holdout-check",
        "lean4:l1-glue",
        "v0.1.0",
        "proj:2026",
        "A",
        &"a".repeat(128),
    ] {
        assert!(
            is_valid_protocol_identifier(valid),
            "expected valid: {valid:?}"
        );
    }
    for invalid in [
        "",
        ".",
        "..",
        "a..b",
        ".dot",
        "-dash",
        "_under",
        "abc\n",
        "a/b",
        &"a".repeat(129),
    ] {
        assert!(
            !is_valid_protocol_identifier(invalid),
            "expected invalid: {invalid:?}"
        );
    }
}

#[test]
fn settlement_event_validation_enforces_sign_and_reversal_invariants() {
    let base = SettlementEvent {
        event_id: "evt-1".into(),
        source: "problem_pass".into(),
        member_id: "Ada".into(),
        subject: "goldbach:L-demo".into(),
        points: 12.5,
        ratio_snapshot: Some(0.5),
        reversal_of: None,
        idempotency_key: "goldbach:sub-1:settle:Ada".into(),
        created_at: 100.0,
    };
    assert!(ProjectAction::RecordSettlement(base.clone())
        .validate("demo")
        .is_ok());

    let mut neg_pass = base.clone();
    neg_pass.points = -1.0;
    assert!(ProjectAction::RecordSettlement(neg_pass)
        .validate("demo")
        .is_err());

    let mut bad_source = base.clone();
    bad_source.source = "floor".into();
    assert!(ProjectAction::RecordSettlement(bad_source)
        .validate("demo")
        .is_err());

    let rev = SettlementEvent {
        event_id: "evt-2".into(),
        source: "reversal".into(),
        points: -12.5,
        ratio_snapshot: None,
        reversal_of: Some("evt-1".into()),
        idempotency_key: "reversal:evt-1".into(),
        ..base.clone()
    };
    assert!(ProjectAction::RecordSettlement(rev.clone())
        .validate("demo")
        .is_ok());

    let mut pos_rev = rev;
    pos_rev.points = 12.5;
    assert!(ProjectAction::RecordSettlement(pos_rev)
        .validate("demo")
        .is_err());
}
