struct RecordingRuntime {
    poll_calls: Mutex<usize>,
    dispatch_calls: Mutex<usize>,
}

impl RecordingRuntime {
    fn new() -> Self {
        Self {
            poll_calls: Mutex::new(0),
            dispatch_calls: Mutex::new(0),
        }
    }

    fn poll_count(&self) -> usize {
        *self.poll_calls.lock().unwrap()
    }

    fn dispatch_count(&self) -> usize {
        *self.dispatch_calls.lock().unwrap()
    }
}

#[async_trait]
impl ExternalVerifierRuntime for RecordingRuntime {
    async fn dispatch_mcp_proof(
        &self,
        _input: McpProofDispatchInput,
    ) -> Result<PublicVerificationJobRecord, DomainError> {
        *self.dispatch_calls.lock().unwrap() += 1;
        Err(DomainError::Internal(
            "read-only submission status query must never dispatch proof jobs".into(),
        ))
    }

    async fn dispatch_mcp_decomposition(
        &self,
        _input: McpDecompositionDispatchInput,
    ) -> Result<McpDecompositionOutcome, DomainError> {
        *self.dispatch_calls.lock().unwrap() += 1;
        Err(DomainError::Internal(
            "read-only submission status query must never dispatch decomposition".into(),
        ))
    }

    async fn poll_mcp_job(
        &self,
        _job_id: &str,
        _now: f64,
    ) -> Result<Option<PublicVerificationJobRecord>, DomainError> {
        *self.poll_calls.lock().unwrap() += 1;
        Ok(None)
    }
}

fn prover_session(member: &str) -> McpSession {
    McpSession::from_auth(AuthContext {
        member_id: Some(member.into()),
        primary_role: Some("prover".into()),
        roles: BTreeSet::from(["prover".to_string()]),
        ..Default::default()
    })
}

fn service(pool: &PgPoolHandle, runtime: &Arc<RecordingRuntime>) -> McpService<PgRepositories> {
    let mut config = McpConfig::default().with_external_verifier(runtime.clone());
    config.native_decomposition = true;
    McpService::new(PgRepositories::new(pool.clone()), config)
}

async fn call_rpc(
    service: &McpService<PgRepositories>,
    session: &McpSession,
    method: &str,
    params: Value,
) -> Value {
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params
    });
    let McpOutcome::Reply(response) = service.dispatch(session, &request, NOW + 500.0).await else {
        panic!("expected MCP reply");
    };
    response
}

async fn call_tool(
    service: &McpService<PgRepositories>,
    session: &McpSession,
    name: &str,
    args: Value,
) -> Value {
    call_rpc(
        service,
        session,
        "tools/call",
        json!({"name": name, "arguments": args}),
    )
    .await
}

fn ok_payload(reply: &Value) -> Value {
    assert!(
        reply.get("error").is_none(),
        "unexpected RPC error: {reply}"
    );
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    serde_json::from_str(
        reply["result"]["content"][0]["text"]
            .as_str()
            .expect("tool result text"),
    )
    .expect("tool result JSON")
}

fn tool_error_text(reply: &Value) -> String {
    assert!(
        reply.get("error").is_none(),
        "expected tool error, not RPC error: {reply}"
    );
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn rpc_error_code(reply: &Value) -> i64 {
    reply["error"]["code"]
        .as_i64()
        .unwrap_or_else(|| panic!("expected JSON-RPC error object, got {reply}"))
}

async fn query_status(
    service: &McpService<PgRepositories>,
    session: &McpSession,
    args: Value,
) -> Value {
    let reply = call_tool(service, session, "get_verification_job", args).await;
    ok_payload(&reply)
}

fn sub_args(operation: &str, node_id: &str, lease_epoch: i32, submission_id: &str) -> Value {
    json!({
        "operation": operation,
        "node_id": node_id,
        "lease_epoch": lease_epoch,
        "submission_id": submission_id
    })
}

fn sorted_strings(value: &Value) -> Vec<String> {
    let mut out: Vec<String> = value
        .as_array()
        .expect("child_node_ids array")
        .iter()
        .map(|v| v.as_str().expect("string node id").to_string())
        .collect();
    out.sort();
    out
}

fn str_vec(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|s| (*s).to_string()).collect()
}
