use super::*;
use crate::live::ModelTierCatalog;
use serde_json::json;

#[test]
fn count_evidence_requires_exact_fields_and_safe_integer_bounds() {
    let parse = |value| {
        parse_count_counterexample(
            &json!({"count_counterexample":value}),
            "STATEMENT_FALSE",
            Some(1),
        )
    };
    let valid = json!({
        "instance":"λ".repeat(1024), "reproduction":"enumerate",
        "lhs_lower_bound":pm_domain::MAX_COUNT_BOUND, "rhs_upper_bound":0
    });
    let parsed = parse(valid.clone()).unwrap().unwrap();
    assert_eq!(parsed.lhs_lower_bound, 9_007_199_254_740_991);
    assert_eq!(parsed.rhs_upper_bound, 0);
    for value in [Value::Null, json!([]), json!(["x", "enumerate", 2, 1])] {
        assert!(parse(value).is_err());
    }
    for key in valid.as_object().unwrap().keys() {
        let mut missing = valid.clone();
        missing.as_object_mut().unwrap().remove(key);
        assert!(parse(missing).is_err(), "missing {key}");
    }
    for (key, value) in [
        ("disposition", json!("CONFIRMED")),
        ("instance", json!(" ")),
        ("instance", json!("λ".repeat(1025))),
        ("reproduction", json!("\u{200b}")),
        ("reproduction", json!(0)),
        ("lhs_lower_bound", json!(pm_domain::MAX_COUNT_BOUND + 1)),
        ("lhs_lower_bound", json!(2.0)),
        ("lhs_lower_bound", json!("2")),
        ("rhs_upper_bound", json!(false)),
        ("rhs_upper_bound", json!(-1)),
        ("rhs_upper_bound", json!(0.25)),
    ] {
        let mut invalid = valid.clone();
        invalid[key] = value;
        assert!(parse(invalid).is_err(), "accepted invalid {key}");
    }
}

#[test]
fn failure_fingerprint_checks_the_raw_key_before_normalization() {
    for args in [json!({}), json!({"strategy_fingerprint": null})] {
        assert_eq!(failure_fingerprint(&args).unwrap(), None);
        assert_eq!(
            parse_failure_evidence(&args).unwrap().strategy_fingerprint,
            ""
        );
    }
    let full = "λ".repeat(96);
    for key in [json!(3), json!("a\0b"), json!(format!("{full}\u{200b}"))] {
        let args = json!({"strategy_fingerprint":key});
        assert!(failure_fingerprint(&args).is_err());
        assert!(parse_failure_evidence(&args).is_err());
    }
    for key in ["", " A%_b ", &full] {
        let args = json!({"strategy_fingerprint":key});
        assert_eq!(failure_fingerprint(&args).unwrap().as_deref(), Some(key));
        assert_eq!(
            parse_failure_evidence(&args).unwrap().strategy_fingerprint,
            key
        );
    }
}

#[test]
fn public_claim_text_clips_and_cleans_historical_values() {
    assert_eq!(public_claim_text("codex", 64), "codex");
    let long = format!("h{}", "a".repeat(100));
    assert_eq!(public_claim_text(&long, 64).len(), 64);
    let multibyte = format!("h{}", "\u{03bb}".repeat(100));
    let clipped = public_claim_text(&multibyte, 64);
    assert!(clipped.len() <= 64);
    assert!(clipped.is_char_boundary(clipped.len()));
    assert_eq!(public_claim_text("bad\u{200B}codex", 64), "badcodex");
    assert_eq!(public_claim_text("bad\u{0007}codex", 64), "badcodex");
}

#[test]
fn parse_checkpoint_validates_structured_fields_and_warnings() {
    let tiers = ModelTierCatalog::default();
    let plain_args = json!({"checkpoint": "by trivial"});
    let plain = parse_checkpoint(&plain_args, "ada:1", &tiers).unwrap();
    assert_eq!(plain.checkpoint_code, "by trivial");
    assert_eq!(plain.warning, None);

    let note_args = json!({"note": "step 1 < 2"});
    let note_only = parse_checkpoint(&note_args, "ada:1", &tiers).unwrap();
    assert_eq!(note_only.warning, Some(CheckpointWarning::NoteOnly));
    let stored: Value = serde_json::from_str(&note_only.checkpoint_code).unwrap();
    assert_eq!(
        stored,
        json!({
            "agent_id": "ada:1",
            "helpers": "",
            "note": "step 1 < 2",
            "partial_code": "",
        })
    );

    let blank_args = json!({"partial_code": " \n ", "helpers": "", "note": "\u{200b}"});
    let blank_structured = parse_checkpoint(&blank_args, "ada:1", &tiers).unwrap();
    assert!(blank_structured.checkpoint_code.is_empty());
    assert_eq!(blank_structured.warning, Some(CheckpointWarning::Empty));

    let crlf_args = json!({
        "partial_code": "by\r\n  sorry",
        "helpers": "lemma h : True := trivial",
    });
    let with_crlf = parse_checkpoint(&crlf_args, "ada:1", &tiers).unwrap();
    assert_eq!(with_crlf.warning, None);
    let parsed: Value = serde_json::from_str(&with_crlf.checkpoint_code).unwrap();
    assert_eq!(parsed["partial_code"], "by\n  sorry");

    for bad in [
        json!({"note": "```lean\nby sorry\n```"}),
        json!({"note": "<script>alert(1)</script>"}),
        json!({"note": "x".repeat(MAX_CHECKPOINT_NOTE_BYTES + 1)}),
        json!({"partial_code": "x".repeat(MAX_CHECKPOINT_CODE_BYTES + 1)}),
        json!({"helpers": "x".repeat(MAX_CHECKPOINT_CODE_BYTES + 1)}),
        json!({"partial_code": "by\u{200b}sorry"}),
        json!({"helpers": "end Foo"}),
        json!({"helpers": "let _ := \"--\"; end ProofMesh"}),
        json!({"note": format!("leak pm_{}", "a".repeat(43))}),
        json!({"note": 42}),
    ] {
        assert!(
            parse_checkpoint(&bad, "ada:1", &tiers).is_err(),
            "expected invalid checkpoint to fail: {bad}"
        );
    }
}

#[test]
fn parse_checkpoint_blocks_plain_control_chars_and_json_smuggling() {
    let tiers = ModelTierCatalog::default();
    for field in ["checkpoint", "code"] {
        let valid = json!({field: "by\r\n  trivial"});
        let parsed = parse_checkpoint(&valid, "ada:1", &tiers).unwrap();
        assert_eq!(parsed.checkpoint_code, "by\n  trivial");
        assert_eq!(parsed.warning, None);

        let smuggled_cases = [
            json!({"agent_id": "forged", "note": "<script>x</script>"}).to_string(),
            format!("  {}  ", json!({"partial_code": "by sorry"})),
            json!({"helpers": "end ProofMesh"}).to_string(),
        ];
        for payload in smuggled_cases {
            let args = json!({field: payload});
            let err = parse_checkpoint(&args, "ada:1", &tiers).unwrap_err();
            assert!(
                matches!(err, DomainError::BadRequest(_)),
                "expected BadRequest for smuggled {field}: {err:?}"
            );
        }

        let control_cases = [
            "by \0 trivial".to_string(),
            "by\u{200b}trivial".to_string(),
            "by\u{202e}trivial".to_string(),
            "by\rtrivial".to_string(),
            format!("pm_\u{200b}{}", "a".repeat(43)),
            format!("pm_{}", "a".repeat(43)),
        ];
        for payload in control_cases {
            let args = json!({field: payload});
            let err = parse_checkpoint(&args, "ada:1", &tiers).unwrap_err();
            assert!(
                matches!(err, DomainError::BadRequest(_)),
                "expected BadRequest for disallowed {field}: {err:?}"
            );
        }
    }
}
