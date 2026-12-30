// Only the external verdicts are simulated. The bridge selects and inlines
// "easy", assembles the remaining obligation and settles the job in PostgreSQL.
struct Verifier;

#[async_trait]
impl ExternalVerifierApi for Verifier {
    fn trusted_scope(&self) -> Option<(&str, &str)> {
        Some(("lean4:l1", "lean436"))
    }

    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        Ok(payload.request.request_id.clone())
    }

    async fn enqueue_trusted_request(
        &self,
        _: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        unreachable!("only Lean jobs are expected")
    }

    async fn poll_trusted_status(
        &self,
        req: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        if req.capability == "lean4:l1-draft" {
            return Ok(TrustedJobStatus::DraftCompleted {
                outcome: if req.work_id == "easy" {
                    "passed"
                } else {
                    "failed"
                }
                .into(),
                failure_class: None,
                detail: None,
                worker_id: None,
                peak_rss_mb: None,
            });
        }
        Ok(TrustedJobStatus::Completed {
            outcome: "passed".into(),
            verified: true,
            trusted: true,
            failure_class: None,
            receipt_json: json!({}),
        })
    }
}

async fn decompose(repo: &PgRepositories, mut args: Value, now: f64) -> CommitDecompositionOutcome {
    let bridge = ExternalVerifierBridge::new(repo.clone(), Arc::new(Verifier));
    let mut config = McpConfig::default().with_external_verifier(Arc::new(bridge));
    config.native_decomposition = true;
    let service = McpService::new(repo.clone(), config);
    let session = McpSession::from_auth(AuthContext {
        member_id: Some("Ada".into()),
        primary_role: Some("prover".into()),
        roles: ["prover".into()].into(),
        ..Default::default()
    });
    args["node_id"] = json!("root");
    args["agent_id"] = json!("Ada:1");
    args["lease_epoch"] = json!(1);
    args["submission_id"] = json!("split");
    let call = json!({
        "jsonrpc":"2.0", "id":1, "method":"tools/call",
        "params":{"name":"decompose_node", "arguments":args}
    });
    let McpOutcome::Reply(reply) = service.dispatch(&session, &call, now).await else {
        panic!("expected MCP reply")
    };
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn draft_auto_close_clears_absorbed_keep_or_preserves_the_survivors_clock() {
    for keep in ["easy", "child"] {
        let Some(f) = Fixture::new().await else {
            return;
        };
        f.request_parent().await;
        let args = json!({
            "mode":"refinement", "glue_proof":"by decide", "keep_child_id":keep,
            "child_specs":[
                {"node_id":"easy","statement":"True ∧ True"},
                {"node_id":"child","statement":"∀ a b : Nat, a * b = b * a"}
            ]
        });
        let result = decompose(&f.repo, args, REQUEST + 1.).await;
        assert_eq!(result.children.len(), 1);
        assert_eq!(result.children[0].node_id, "child");
        let (absent, sessions, receipt): (bool, i64, Option<String>) = sqlx::query_as(
            "SELECT NOT EXISTS (SELECT 1 FROM nodes WHERE node_id='easy'),
                    (SELECT count(*) FROM contribution_sessions WHERE node_id <> 'root'),
                    kept_node_id FROM submission_receipts WHERE node_id='root'",
        )
        .fetch_one(f.pool.pool())
        .await
        .unwrap();
        assert!(absent);
        if keep == "easy" {
            assert!(result.kept_claim.is_none());
            assert_eq!((sessions, receipt), (0, None));
            let open: bool = sqlx::query_scalar(
                "SELECT status='OPEN' AND claimed_by IS NULL AND lease_started_at IS NULL
                 AND lease_epoch=0 FROM nodes WHERE node_id='child'",
            )
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
            assert!(open);
        } else {
            assert_eq!(result.kept_claim.unwrap().node_id, "child");
            assert_eq!((sessions, receipt), (1, Some("child".into())));
            f.assert_kept("child", "Ada:1", Some(START)).await;
        }
        f.assert_request("PENDING").await;
        f.finish().await;
    }
}

#[tokio::test]
async fn multiple_unresolved_obligations_start_a_fresh_hold() {
    for new_sibling in [true, false] {
        let Some(f) = Fixture::new().await else {
            return;
        };
        f.request_parent().await;
        let mut split = refinement(REQUEST + 1.);
        if new_sibling {
            split.shared_child_ids.clear();
            split.children.push(ChildNodeSpec {
                node_id: "other".into(),
                statement: "3 < 4".into(),
                difficulty: "normal".into(),
                ..Default::default()
            });
        } else {
            sqlx::query("UPDATE nodes SET status='OPEN' WHERE node_id='shared'")
                .execute(f.pool.pool())
                .await
                .unwrap();
        }
        f.repo.commit_decomposition(&split).await.unwrap();
        f.assert_kept("child", "Ada:1", None).await;
        let err = f
            .repo
            .request_preemption(&request("child", TRANSFER), &|_| false)
            .await
            .unwrap_err();
        assert!(matches!(err, DataError::Conflict(msg) if msg.contains("threshold")));
        f.finish().await;
    }
}
