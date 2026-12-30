fn prover_session(member: &str, agent_suffix: &str) -> McpSession {
    McpSession::from_auth(AuthContext {
        member_id: Some(member.into()),
        roles: BTreeSet::from(["prover".to_string()]),
        primary_role: Some("prover".into()),
        agent_id: Some(format!("{member}:{agent_suffix}")),
        ..Default::default()
    })
}

#[allow(clippy::too_many_arguments)]
fn mcp_submit_args(
    node_id: &str,
    agent_id: &str,
    proof_body: &str,
    lease_epoch: Option<i32>,
    submission_id: Option<&str>,
) -> Value {
    let mut m = serde_json::Map::new();
    m.insert("node_id".into(), json!(node_id));
    m.insert("agent_id".into(), json!(agent_id));
    m.insert("proof_body".into(), json!(proof_body));
    m.insert("helpers".into(), json!(""));
    if let Some(ep) = lease_epoch {
        m.insert("lease_epoch".into(), json!(ep));
    }
    if let Some(sid) = submission_id {
        m.insert("submission_id".into(), json!(sid));
    }
    Value::Object(m)
}

async fn mcp_call_tool(
    service: &McpService<PgRepositories>,
    session: &McpSession,
    tool: &str,
    args: Value,
    now: f64,
) -> Value {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": tool, "arguments": args}
    });
    match service.dispatch(session, &msg, now).await {
        McpOutcome::Reply(v) => v,
        McpOutcome::NotificationAccepted => panic!("expected JSON-RPC reply"),
    }
}

fn assert_tool_error_text(reply: &Value) -> String {
    assert!(
        reply.get("error").is_none(),
        "expected tool error reply, got {reply}"
    );
    assert_eq!(
        reply["result"]["isError"], true,
        "expected isError=true, got {reply}"
    );
    reply["result"]["content"][0]["text"]
        .as_str()
        .expect("error text")
        .to_string()
}

fn assert_tool_ok_json(reply: &Value) -> Value {
    assert!(
        reply.get("error").is_none(),
        "unexpected RPC error: {reply}"
    );
    assert_eq!(
        reply["result"]["isError"], false,
        "expected isError=false, got {reply}"
    );
    serde_json::from_str(
        reply["result"]["content"][0]["text"]
            .as_str()
            .expect("tool result text"),
    )
    .expect("tool result JSON")
}

#[allow(clippy::too_many_arguments)]
fn mcp_dispatch_input(
    node_id: &str,
    proof_body: &str,
    agent_id: &str,
    member_id: &str,
    epoch: Option<i32>,
    sub_id: Option<&str>,
    explicit: bool,
    now: f64,
) -> McpProofDispatchInput {
    let payload = json!({
        "proof_body": proof_body,
        "helpers": "",
        "imports": ["Mathlib"],
        "tokens": [10, 20, 30]
    });
    let digest = submission_payload_digest(&payload);
    McpProofDispatchInput {
        operation: "submit_proof".into(),
        node_id: node_id.into(),
        proof_body: proof_body.into(),
        helpers: String::new(),
        imports: Some(vec!["Mathlib".into()]),
        verifier_channel: pm_domain::VerifierChannel::Default,
        modules: None,
        agent_id: agent_id.into(),
        member_id: member_id.into(),
        authenticated_member: Some(member_id.into()),
        instance_session: None,
        primary_role: Some("prover".into()),
        lease_epoch: epoch,
        submission_id: sub_id.map(str::to_string),
        explicit_submission: explicit,
        request_digest: digest,
        payload_json: payload.to_string(),
        lease_ttl_seconds: 1800.0,
        now,
    }
}

fn commit_req_for_job(job: &ExternalVerificationJobRecord, now: f64) -> CommitVerifiedProofRequest {
    CommitVerifiedProofRequest {
        node_id: job.node_id.clone(),
        agent_id: job.agent_id.clone(),
        member_key: job.member_id.clone(),
        lease_epoch: job.lease_epoch,
        expected_version: job.node_version,
        proof_body: "by trivial".into(),
        helpers: String::new(),
        imports: vec!["Mathlib".into()],
        input_tokens: 10,
        output_tokens: 20,
        total_tokens: 30,
        submission_id: job.explicit_submission.then(|| job.submission_id.clone()),
        request_digest: job.explicit_submission.then(|| job.request_digest.clone()),
        now,
    }
}
