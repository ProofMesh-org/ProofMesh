//! Unit tests for `pm_service::planning` merged from `ProofMesh-Bench-Lean4` (`DEC-19` Option A).

use pm_domain::assembly::{assemblable_set, validate_assembly_graph, AssemblyNode};
use pm_service::mcp::skeleton::{
    check_child_statement_attributes, check_scoped_fragment, contains_placeholder_token,
    expand_skeleton, visible_lean_source,
};
use pm_service::planning::{
    build_decomposition_draft, build_leaf_draft, check_draft_replay, check_receipt_work_version,
    verify_source, DecompositionDraftInput, LeafDraftInput, ReplayOutcome, SourceDelivery,
    SourceRef, VerifiedSource,
};
use sha2::{Digest, Sha256};

const SAMPLE_REPORT: &str = "{\n  \"proof_status\": \"numerical\",\n  \"rough_control_verdict\": \"negative_finding\",\n  \"samples\": [1000, 1002]\n}\n";

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn accepted_source() -> (SourceDelivery, SourceRef) {
    let digest = sha256_hex(SAMPLE_REPORT.as_bytes());
    let delivery = SourceDelivery {
        project_id: "alpha".into(),
        work_id: "probe".into(),
        delivery_id: "del-001".into(),
        version: 1,
        review_status: "accepted".into(),
        verification_status: "unverified".into(),
        evidence_level: "numerical".into(),
        content: SAMPLE_REPORT.into(),
        content_sha256: digest.clone(),
    };
    let expected = SourceRef {
        project_id: "alpha".into(),
        delivery_id: "del-001".into(),
        version: 1,
        expected_content_sha256: digest,
    };
    (delivery, expected)
}

#[test]
fn verify_source_enforces_project_version_review_and_digest() {
    let (delivery, expected) = accepted_source();
    let verified = verify_source(&delivery, &expected).expect("valid accepted source");
    assert_eq!(verified.evidence_level, "numerical");
    assert_eq!(verified.version, 1);

    let mut wrong_project = delivery.clone();
    wrong_project.project_id = "beta".into();
    assert!(verify_source(&wrong_project, &expected).is_err());

    let mut pending = delivery.clone();
    pending.review_status = "pending".into();
    assert!(verify_source(&pending, &expected).is_err());

    let mut wrong_version = delivery.clone();
    wrong_version.version = 2;
    assert!(verify_source(&wrong_version, &expected).is_err());

    let mut tampered = delivery.clone();
    tampered.content.push(' ');
    assert!(verify_source(&tampered, &expected).is_err());

    let mut wrong_ref = expected.clone();
    wrong_ref.expected_content_sha256 = sha256_hex(b"other");
    assert!(verify_source(&delivery, &wrong_ref).is_err());
}

#[test]
fn decomposition_draft_preserves_source_evidence_and_is_unverified() {
    let (delivery, expected) = accepted_source();
    let verified = verify_source(&delivery, &expected).unwrap();
    let skeleton = "\
by
  have h_gap_1000 : (1000 : Nat) % 2 = 0 := by sorry
  have h_gap_1002 : (1002 : Nat) % 2 = 0 := by sorry
  exact And.intro h_gap_1000 h_gap_1002
";
    let input = DecompositionDraftInput {
        project_id: "alpha".into(),
        work_id: "theorem".into(),
        work_version: 1,
        lease_epoch: 1,
        request_id: "req-decomp-1".into(),
        prefix: "sample_gap".into(),
        difficulty: "chore".into(),
        imports: vec!["Init".into()],
        skeleton_source: skeleton.into(),
        source: Some(verified),
    };
    let draft = build_decomposition_draft(&input).expect("valid decomposition draft");
    assert_eq!(draft.kind, "decomposition");
    assert_eq!(draft.evidence_level, "planning_draft");
    assert_eq!(draft.verification_status, "unverified");
    let content: serde_json::Value = serde_json::from_str(&draft.content).unwrap();
    assert_eq!(content["glue"].as_str(), draft.glue.as_deref());
    assert!(content.get("glue_proof").is_none());
    assert_eq!(draft.children.len(), 2);
    assert_eq!(draft.children[0].node_id, "sample_gap_1");
    assert_eq!(draft.children[1].node_id, "sample_gap_2");
    assert!(draft.content.ends_with('\n'));
    assert!(draft.content.contains("\"evidence_level\":\"numerical\""));
    assert!(draft
        .content
        .contains("\"verification_status\":\"unverified\""));
    assert_eq!(draft.content_sha256, sha256_hex(draft.content.as_bytes()));

    let replay = build_decomposition_draft(&input).unwrap();
    assert_eq!(
        check_draft_replay(&draft, &replay).unwrap(),
        ReplayOutcome::IdenticalReplay
    );
    let mut changed = input;
    changed.skeleton_source = skeleton.replace("1002", "1004");
    let modified = build_decomposition_draft(&changed).unwrap();
    assert_eq!(
        check_draft_replay(&draft, &modified).unwrap(),
        ReplayOutcome::RequestIdConflict
    );
}

#[test]
fn leaf_draft_rejects_placeholders_and_stays_unverified() {
    let base = LeafDraftInput {
        project_id: "alpha".into(),
        work_id: "leaf-1".into(),
        work_version: 1,
        lease_epoch: 1,
        request_id: "req-leaf-1".into(),
        frozen_statement: "theorem even_1000 : (1000 : Nat) % 2 = 0".into(),
        imports: vec!["Init".into()],
        proof_body: "by decide".into(),
        source: None,
    };
    let ok = build_leaf_draft(&base).expect("valid leaf candidate");
    assert_eq!(ok.kind, "leaf_proof");
    assert_eq!(ok.verification_status, "unverified");
    assert_eq!(ok.content_sha256, sha256_hex(ok.content.as_bytes()));

    for bad_body in [
        "by sorry",
        "by admit",
        "by exact sorryAx _ false",
        "by let _ := \"--\"; sorry",
        "by let _ := \"/-\"; sorry; let _ := \"-/\"",
        "by end ProofMesh",
        "export Nat (add)",
        "by let s := s!\"{sorry}\"; trivial",
        "by exact «sorryAx» _ false",
        "by exact «sorry»",
        "by have «--» := True; sorry",
        "by let s := r#\"a\"--\"#; admit",
        "by let c := '\\\"'; let s := \" --\"; sorry",
        "by let s := \"unterminated",
        "by\n  /-/- -/\n  sorry\n  -- -/\n  trivial",
        "by let x := (f)'\n  sorry\n  let y := (g)'\n  trivial",
        "by let x := (f)'; end ProofMesh; let y := (g)'",
        "/- later -/",
        "-- todo",
    ] {
        let mut bad = base.clone();
        bad.proof_body = bad_body.into();
        assert!(
            build_leaf_draft(&bad).is_err(),
            "expected rejection for proof_body: {bad_body:?}"
        );
    }

    for ok_body in [
        "by let s := \"sorry\"; trivial",
        "by let s := \"admit sorryAx end export\"; trivial",
        "by let r := r#\"-- sorry\"#; trivial",
        "by let c := '\\''; let q := '\"'; trivial",
        "by let x := (f)' + (g)'; trivial",
        "by have h' : True := trivial; exact h'",
        "-- comment\nby trivial",
    ] {
        let mut good = base.clone();
        good.proof_body = ok_body.into();
        let draft = build_leaf_draft(&good)
            .unwrap_or_else(|e| panic!("expected ok for {ok_body:?}, got {e}"));
        assert_eq!(draft.verification_status, "unverified");
    }
}

#[test]
fn planning_guards_cover_forged_sources_comments_imports_and_child_collisions() {
    assert!(check_receipt_work_version(2, 2).is_ok());
    assert!(check_receipt_work_version(1, 2).is_err());

    let forged = VerifiedSource {
        project_id: "alpha".into(),
        work_id: "probe".into(),
        delivery_id: "del-1".into(),
        version: 0,
        evidence_level: "numerical".into(),
        content_sha256: "not-a-sha".into(),
    };
    assert!(build_leaf_draft(&LeafDraftInput {
        project_id: "alpha".into(),
        work_id: "leaf-forged".into(),
        work_version: 1,
        lease_epoch: 1,
        request_id: "req-forged".into(),
        frozen_statement: "theorem t : True".into(),
        imports: vec!["Init".into()],
        proof_body: "by trivial".into(),
        source: Some(forged),
    })
    .is_err());

    for bad_stmt in ["/- later -/", "-- todo", "/- unclosed", "   \n-- only\n"] {
        assert!(build_leaf_draft(&LeafDraftInput {
            project_id: "alpha".into(),
            work_id: "leaf-stmt".into(),
            work_version: 1,
            lease_epoch: 1,
            request_id: "req-stmt".into(),
            frozen_statement: bad_stmt.into(),
            imports: vec!["Init".into()],
            proof_body: "by trivial".into(),
            source: None,
        })
        .is_err());
    }

    // Import segment matching generated child ID must be rejected.
    assert!(build_decomposition_draft(&DecompositionDraftInput {
        project_id: "alpha".into(),
        work_id: "thm-imp-cap".into(),
        work_version: 1,
        lease_epoch: 1,
        request_id: "req-imp-cap".into(),
        prefix: "goal".into(),
        difficulty: "chore".into(),
        imports: vec!["Mathlib.goal_1".into()],
        skeleton_source: "by\n  have h1 : True := by sorry\n  exact h1\n".into(),
        source: None,
    })
    .is_err());

    // Raw statement containing `@[simp]` (even in comment) must be rejected.
    for bad_skel in [
        "by\n  have h : @[simp] True := by sorry\n  exact h\n",
        "by\n  have h : True -- @[simp]\n    := by sorry\n  exact h\n",
    ] {
        assert!(expand_skeleton(bad_skel, "chore", &["Init".into()], "p").is_err());
        assert!(build_decomposition_draft(&DecompositionDraftInput {
            project_id: "alpha".into(),
            work_id: "thm-attr".into(),
            work_version: 1,
            lease_epoch: 1,
            request_id: "req-attr".into(),
            prefix: "p".into(),
            difficulty: "chore".into(),
            imports: vec!["Init".into()],
            skeleton_source: bad_skel.into(),
            source: None,
        })
        .is_err());
    }

    // Normalized imports & `hard` difficulty produce byte-identical drafts (`C-076`).
    let skel = "by\n  have h1 : True := by sorry\n  exact h1\n";
    let d1 = build_decomposition_draft(&DecompositionDraftInput {
        project_id: "alpha".into(),
        work_id: "thm-norm".into(),
        work_version: 1,
        lease_epoch: 1,
        request_id: "req-norm".into(),
        prefix: "norm".into(),
        difficulty: "hard".into(),
        imports: vec!["Mathlib".into(), "Init".into(), "Init".into()],
        skeleton_source: skel.into(),
        source: None,
    })
    .unwrap();
    let d2 = build_decomposition_draft(&DecompositionDraftInput {
        project_id: "alpha".into(),
        work_id: "thm-norm".into(),
        work_version: 1,
        lease_epoch: 1,
        request_id: "req-norm".into(),
        prefix: "norm".into(),
        difficulty: "hard".into(),
        imports: vec!["Init".into(), "Mathlib".into()],
        skeleton_source: skel.into(),
        source: None,
    })
    .unwrap();
    assert_eq!(d1.content, d2.content);
    assert_eq!(d1.content_sha256, d2.content_sha256);
    assert!(d1.content.contains("\"imports\":[\"Init\",\"Mathlib\"]"));
    assert_eq!(
        check_draft_replay(&d1, &d2).unwrap(),
        ReplayOutcome::IdenticalReplay
    );
}

#[test]
fn skeleton_and_assembly_guards_enforce_canonical_ids_and_quoted_names() {
    assert_eq!(
        contains_placeholder_token("by\n  /-/- -/\n  sorry\n  -- -/\n  trivial"),
        Ok(true)
    );
    assert!(check_scoped_fragment(
        "def «proofMeshExecutorExpectedType_0» : Prop := True",
        "proof_body",
        false
    )
    .is_err());
    assert!(check_scoped_fragment("open; scoped def x := 1", "proof_body", false).is_err());
    assert!(check_child_statement_attributes("True -- @[simp]", "child statement").is_err());
    assert_eq!(visible_lean_source("/-\n-/").unwrap(), "  \n  ");

    // Canonical protocol identifiers reject traversal & leading punctuation.
    let (delivery, expected) = accepted_source();
    for bad_id in [
        "..", ".", "a..b", "..escape", ".hidden", "-flag", "_lead", ":lead",
    ] {
        let mut d = delivery.clone();
        d.project_id = bad_id.into();
        let mut e = expected.clone();
        e.project_id = bad_id.into();
        assert!(
            verify_source(&d, &e).is_err(),
            "expected err for {bad_id:?}"
        );
    }

    // Shared assembly graph validation matches pm-domain.
    let dup_shared = [
        AssemblyNode {
            node_id: "root",
            parent_node_id: None,
            depends_on: &[],
            status: "DECOMPOSED",
            shared_children: vec!["leaf", "leaf"],
            has_assembly_body: true,
        },
        AssemblyNode {
            node_id: "leaf",
            parent_node_id: None,
            depends_on: &[],
            status: "VERIFIED",
            shared_children: vec![],
            has_assembly_body: true,
        },
    ];
    assert!(validate_assembly_graph(&dup_shared).is_err());
    assert!(assemblable_set(&dup_shared).is_empty());
}
