use super::*;

#[tokio::test]
async fn import_hints_preserve_source_digest_permissions_and_submission_replays() {
    let ctx = sample_leaf();
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(ctx.clone());
    let api = FakeApi::new(
        true,
        Ok(TrustedJobStatus::Pending {
            state: "queued".into(),
        }),
    );
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());
    for (id, op, imports, auto) in [
        ("inherited", "verify_draft", None, false),
        (
            "explicit",
            "submit_proof",
            Some(vec!["Mathlib".into()]),
            false,
        ),
        (
            "precise",
            "verify_draft",
            Some(vec!["Mathlib.Data.Nat.Prime.Basic".into()]),
            false,
        ),
        ("empty", "verify_draft", Some(vec![]), false),
        ("opt-in", "verify_draft", None, true),
    ] {
        let mut input = sample_dispatch(op, Some(id), &"b".repeat(64));
        input.imports = imports;
        let mut payload = json!({"proof_body":input.proof_body,"helpers":""});
        if let Some(imports) = &input.imports {
            payload["imports"] = json!(imports);
        }
        if auto {
            payload["auto_narrow_init"] = json!(true);
        }
        input.request_digest = crate::mcp::submission_payload_digest(&payload);
        input.payload_json = payload.to_string();
        let expected = assemble_leaf_obligation(
            &ctx,
            &input.proof_body,
            "",
            if auto {
                Some(&[])
            } else {
                input.imports.as_deref()
            },
        )
        .unwrap();
        let (job, hint) = bridge
            .dispatch_mcp_proof_with_hints(input.clone(), auto)
            .await
            .unwrap();
        let sent = api
            .enqueued_payloads
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        assert_eq!(sent.source, expected.source);
        if matches!(id, "explicit" | "inherited") {
            assert_eq!(
                sent.request.content_sha256,
                "29bc5cab74884c7fbb072d11ee524c3a218ae502f716a5ae41e3919f349745d9"
            );
        }
        assert_eq!(sent.request.content_sha256, expected.content_sha256);
        assert_eq!(sent.allowed_imports, expected.allowed_imports);
        assert_eq!(sent.signatures, [expected.signature]);
        if matches!(id, "empty" | "precise") {
            assert!(hint.is_none());
        } else {
            let reply = hint.as_ref().unwrap();
            assert_eq!(reply["broad_mathlib_root"], !auto);
            assert_eq!(reply["suggested_imports"], json!([]));
        }
        let stored = repo.0.lock().unwrap().jobs[&job.job_id].clone();
        assert_eq!(stored.request_digest, input.request_digest);
        let saved: Value = serde_json::from_str(&stored.payload_json).unwrap();
        assert_eq!(saved["imports"], json!(expected.effective_imports));
        let (same, replay) = bridge
            .dispatch_mcp_proof_with_hints(input, auto)
            .await
            .unwrap();
        assert_eq!(job.job_id, same.job_id);
        assert_eq!(hint, replay);
    }
    assert_eq!(api.enqueued_payloads.lock().unwrap().len(), 5);
    assert_eq!(
        bridge
            .import_metrics
            .count(ImportPath::Draft, ImportProfile::None),
        2
    );
}

#[test]
fn import_hints_opt_in_never_rewrites_explicit_final_ambiguous_or_contextual_proofs() {
    let ctx = sample_leaf();
    let mut input = sample_dispatch("verify_draft", None, &"c".repeat(64));
    let unchanged = |ctx: &LeafVerificationContext, input: &McpProofDispatchInput| {
        let (assembled, _) = assemble_with_hint(ctx, input, true).unwrap();
        assert!(assembled.source.starts_with("import Mathlib\n"));
    };
    unchanged(&ctx, &input);
    input.imports = Some(vec!["Secret".into()]);
    assert!(assemble_with_hint(&ctx, &input, true).is_err());
    input.imports = None;
    input.operation = "submit_proof".into();
    unchanged(&ctx, &input);
    input.operation = "verify_draft".into();
    unchanged(
        &LeafVerificationContext {
            shared_prelude: "-- comment".into(),
            ..ctx.clone()
        },
        &input,
    );
    unchanged(
        &LeafVerificationContext {
            deps: vec![LeafDependencyStatement {
                node_id: "d".into(),
                statement: "True".into(),
                imports: vec![],
            }],
            ..ctx.clone()
        },
        &input,
    );
    input.helpers = "-- comment".into();
    unchanged(&ctx, &input);
    input.helpers.clear();
    for body in [
        "by ring",
        "by linarith",
        "by norm_num",
        "by simp [Nat.Prime]",
        "by unknown",
    ] {
        input.proof_body = body.into();
        unchanged(&ctx, &input);
    }
}
