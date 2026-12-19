//! A public job and its L1 execution are created together. The execution ID in
//! runner is durable, so settling a verdict needs neither an in-memory waiter
//! nor a second lease. Never hold a transaction while a Worker compiles.
use crate::{DataError, PgRepositories};
use pm_domain::{
    CommitVerifiedProofRequest, EnqueueVerificationJobRequest, PublicVerificationJobRecord,
};
use serde_json::{json, Value};
use sqlx::{postgres::PgRow, Connection, PgConnection, Row};

pub(super) struct Obligation {
    pub task_id: String,
    pub imports: Vec<String>,
    pub source: String,
    pub signature: String,
    pub target: String,
    pub required_imports: Vec<String>,
    pub required_modules: Vec<String>,
}

fn strings(raw: &str) -> Result<Vec<String>, DataError> {
    serde_json::from_str(raw).map_err(|e| DataError::Decode(e.to_string()))
}

fn proposition(s: &str) -> String {
    if !s.contains(['\n', '\r']) && !s.contains(":=") && !s.contains("--") {
        return format!("({s})");
    }
    format!("(\n  {}\n)", s.replace('\n', "\n  "))
}

pub(super) async fn obligation(
    db: &mut PgConnection,
    node: &str,
    body: &str,
    helpers: &str,
    extra: &[String],
    children: &[(String, String)],
    shared: &[String],
) -> Result<Obligation, DataError> {
    let row = sqlx::query(
        "SELECT n.statement,n.task_id,n.imports,n.depends_on,t.allowed_imports,
        t.shared_prelude,t.trusted_module_versions,t.overlay_pins,t.backend,t.status
        FROM nodes n JOIN tasks t USING(task_id) WHERE n.node_id=$1",
    )
    .bind(node)
    .fetch_one(&mut *db)
    .await?;
    if row.try_get::<&str, _>("backend")? != "lean"
        || !matches!(
            row.try_get::<&str, _>("status")?,
            "ACTIVE" | "GOLDBACH_STANDBY"
        )
    {
        return Err(DataError::Conflict(
            "native verification requires an active Lean task".into(),
        ));
    }
    let task_id: String = row.try_get("task_id")?;
    let allowed = strings(row.try_get("allowed_imports")?)?;
    let mut imports = strings(row.try_get("imports")?)?;
    let mut hypotheses = Vec::new();
    let deps = strings(row.try_get("depends_on")?)?;
    let mut inherited = Vec::new();
    // One node may be both a prerequisite and a shared child. Bind it once
    // without changing the caller's first-seen order or either graph edge.
    let mut seen = std::collections::BTreeSet::new();
    for id in deps.iter().chain(shared) {
        if !seen.insert(id.as_str()) {
            continue;
        }
        let (statement, modules) = sqlx::query_as::<_, (String, String)>(
            "SELECT statement,imports FROM nodes WHERE node_id=$1 AND task_id=$2 AND status<>'PRUNED'",
        )
        .bind(id)
        .bind(&task_id)
        .fetch_optional(&mut *db)
        .await?
        .ok_or_else(|| DataError::Conflict(format!("missing hypothesis {id}")))?;
        inherited.extend(strings(&modules)?);
        hypotheses.push((id.clone(), statement));
    }
    hypotheses.extend_from_slice(children);
    // Hypotheses must typecheck in the same environment as the target.
    // Apply the same allowlist and build pins to inherited and explicit imports.
    for module in extra.iter().chain(&inherited) {
        if !imports.contains(module) {
            if !allowed.contains(module) {
                return Err(DataError::Conflict(format!("import not allowed: {module}")));
            }
            imports.push(module.clone());
        }
    }
    imports.sort();
    imports.dedup();
    let pins: Value = serde_json::from_str(row.try_get("trusted_module_versions")?)
        .map_err(|e| DataError::Decode(e.to_string()))?;
    let overlays: Value = serde_json::from_str(row.try_get("overlay_pins")?)
        .map_err(|e| DataError::Decode(e.to_string()))?;
    let mut required_imports = Vec::new();
    let mut required_modules = Vec::new();
    let mut source = String::new();
    for module in &imports {
        source.push_str(&format!("import {module}\n"));
        if overlays.get(module).is_some() {
            return Err(DataError::Unavailable(
                "pinned overlays require the compatibility runner".into(),
            ));
        }
        // Workers match bare names against modules, and build references against
        // module_builds. Only pinned builds belong in the execution manifest.
        let pin =
            if let Some(item) = pins["modules"].get(module) {
                Some(item["build_sha256"].as_str().ok_or_else(|| {
                    DataError::Conflict(format!("missing build pin for {module}"))
                })?)
            } else {
                pins.get(module).and_then(Value::as_str)
            };
        if let Some(pin) = pin {
            let build = format!("{module}@{pin}");
            required_modules.push(build.clone());
            required_imports.push(build);
        } else {
            required_imports.push(module.clone());
        }
    }
    // Keep the original ordering of build references across rolling upgrades.
    required_modules.sort();
    let prelude: &str = row.try_get("shared_prelude")?;
    if !prelude.is_empty() {
        source.push_str(&format!(
            "section\nnamespace ProofMesh.Shared\n{prelude}\nend ProofMesh.Shared\nend\n"
        ));
    }
    if !node.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(DataError::Conflict("invalid Lean node identifier".into()));
    }
    let namespace = format!("ProofMesh.Node_{node}");
    source.push_str(&format!("section\nnamespace {namespace}\n"));
    let mut signature = "theorem goal".to_owned();
    let mut frozen = String::new();
    for (id, stmt) in hypotheses {
        if !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(DataError::Conflict("invalid hypothesis identifier".into()));
        }
        let term = proposition(&stmt);
        source.push_str(&format!("example : Prop := {term}\n"));
        signature.push_str(&format!(" ({id} : {term})"));
        frozen.push_str(&format!("{term} → "));
    }
    let target = proposition(row.try_get("statement")?);
    signature.push_str(&format!(" : {target}"));
    if !helpers.trim().is_empty() || !frozen.is_empty() {
        source.push_str(&format!("private abbrev proofMeshFrozenType : Prop :=\n  {frozen}{target}\nsection ProofMeshHelpers\n{helpers}\n"));
    }
    source.push_str(&format!(
        "{signature} :=\n  {}\n",
        body.replace('\n', "\n  ")
    ));
    if !helpers.trim().is_empty() || !frozen.is_empty() {
        source.push_str("end ProofMeshHelpers\nexample : proofMeshFrozenType := @goal\n");
    }
    source.push_str(&format!("end {namespace}\nend\n"));
    Ok(Obligation {
        task_id,
        imports,
        source,
        signature,
        target: format!("{namespace}.goal"),
        required_imports,
        required_modules,
    })
}

pub(super) struct Submission<'a> {
    pub operation: &'a str,
    pub member: &'a str,
    pub agent: &'a str,
    pub node: &'a str,
    pub epoch: i32,
    pub id: &'a str,
    pub digest: &'a str,
    pub now: f64,
}

pub(super) async fn queue(
    db: &mut PgConnection,
    job: &Obligation,
    key: Submission<'_>,
) -> Result<String, DataError> {
    let draft = key.operation == "verify_draft";
    let mathlib = job
        .imports
        .iter()
        .any(|name| name == "Mathlib" || name.starts_with("Mathlib."));
    Ok(sqlx::query_scalar("INSERT INTO verification_jobs(
        job_id,kind,backend,status,source,expected_signature,audit_target,allowed_imports,
        requires_mathlib,required_imports,required_modules,trust_tier,preferred_member_id,created_at,task_id,node_id,
        submission_operation,submission_member_id,submission_agent_id,submission_lease_epoch,
        submission_id,submission_request_digest,expires_at,allow_sorry,source_sha256)
        VALUES('native_' || gen_random_uuid()::text,'L1','lean','QUEUED',$1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$10+1800,$19,encode(sha256(convert_to($1,'UTF8')),'hex'))
        RETURNING job_id")
        .bind(&job.source)
        .bind(&job.signature)
        .bind((!draft).then_some(&job.target))
        .bind(json!(job.imports).to_string())
        .bind(i32::from(mathlib))
        .bind(json!(job.required_imports).to_string())
        .bind(json!(job.required_modules).to_string())
        .bind(if draft {"DRAFT"} else {"AUTHORITATIVE"})
        .bind(draft.then_some(key.member))
        .bind(key.now)
        .bind(&job.task_id)
        .bind(key.node)
        .bind(key.operation)
        .bind(key.member)
        .bind(key.agent)
        .bind(key.epoch)
        .bind(key.id)
        .bind(key.digest)
        .bind(i32::from(draft))
        .fetch_one(db)
        .await?)
}

#[derive(serde::Deserialize)]
struct ProofPayload {
    proof_body: String,
    #[serde(default)]
    helpers: String,
    #[serde(default)]
    imports: Vec<String>,
    #[serde(default)]
    tokens: [i64; 3],
}

pub(super) async fn dispatch(
    db: &mut PgConnection,
    req: &EnqueueVerificationJobRequest,
    public: &mut PublicVerificationJobRecord,
) -> Result<(), DataError> {
    let payload: ProofPayload =
        serde_json::from_str(&req.request_json).map_err(|e| DataError::Decode(e.to_string()))?;
    let job = obligation(
        db,
        &req.node_id,
        &payload.proof_body,
        &payload.helpers,
        &payload.imports,
        &[],
        &[],
    )
    .await?;
    let execution_id = queue(
        db,
        &job,
        Submission {
            operation: &req.operation,
            member: &req.member_id,
            agent: &req.agent_id,
            node: &req.node_id,
            epoch: public.lease_epoch,
            id: &public.submission_id,
            digest: &req.request_digest,
            now: req.now,
        },
    )
    .await?;
    sqlx::query("UPDATE public_verification_jobs SET status='RUNNING',runner=$2 WHERE job_id=$1")
        .bind(&public.job_id)
        .bind(execution_id)
        .execute(db)
        .await?;
    public.status = "RUNNING".into();
    Ok(())
}

pub(super) fn passed(result: &Value) -> bool {
    result["ok"] == true
        && result["compiler_checked"] == true
        && result["guard_ok"] == true
        && result["backend"] == "lean"
}

fn proof_commit_request(row: &PgRow, now: f64) -> Result<CommitVerifiedProofRequest, DataError> {
    if row.try_get::<&str, _>("trust_tier")? != "AUTHORITATIVE" {
        return Err(DataError::Conflict("expected authoritative proof".into()));
    }
    let raw = row
        .try_get::<Option<&str>, _>("request_json")?
        .ok_or_else(|| DataError::Decode("missing proof request".into()))?;
    let payload: ProofPayload =
        serde_json::from_str(raw).map_err(|_| DataError::Decode("invalid proof request".into()))?;
    let [input_tokens, output_tokens, total_tokens] = payload.tokens;
    Ok(CommitVerifiedProofRequest {
        node_id: row.try_get("node_id")?,
        agent_id: row.try_get("agent_id")?,
        member_key: row.try_get("member_id")?,
        lease_epoch: row.try_get("lease_epoch")?,
        expected_version: row.try_get("node_version")?,
        proof_body: payload.proof_body,
        helpers: payload.helpers,
        imports: strings(row.try_get("allowed_imports")?)?,
        input_tokens,
        output_tokens,
        total_tokens,
        submission_id: Some(row.try_get("submission_id")?),
        request_digest: Some(row.try_get("request_digest")?),
        now,
    })
}

impl PgRepositories {
    pub async fn settle_native_verification(&self, now: f64) -> Result<bool, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        // Match the enqueue lock order. Skip busy nodes so multiple Hosts can drain safely.
        let Some(row) = sqlx::query(
            "SELECT p.*,w.status AS verdict,w.result_json AS receipt,w.allowed_imports,
            w.execution_class,w.trust_tier FROM public_verification_jobs p
            JOIN verification_jobs w ON w.job_id=p.runner JOIN nodes n ON n.node_id=p.node_id
            WHERE p.status='RUNNING' AND p.runner LIKE 'native\\_%'
              AND w.status IN ('DONE','FAILED','EXPIRED')
            ORDER BY p.seq LIMIT 1 FOR UPDATE OF n SKIP LOCKED",
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(false);
        };
        let job: &str = row.try_get("job_id")?;
        let current: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM public_verification_jobs
             WHERE job_id=$1 AND status='RUNNING' AND runner=$2)",
        )
        .bind(job)
        .bind(row.try_get::<&str, _>("runner")?)
        .fetch_one(&mut *tx)
        .await?;
        if !current {
            return Ok(true);
        }
        let operation: &str = row.try_get("operation")?;
        let mut result = row.try_get::<Option<&str>, _>("receipt")?
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({
                "ok":false, "retryable":true, "errors":["Worker execution expired or missing receipt"]
            }));
        result["execution_class"] = json!(row.try_get::<Option<&str>, _>("execution_class")?);
        let mut ok = row.try_get::<&str, _>("verdict")? == "DONE" && passed(&result);
        if ok && operation == "submit_proof" {
            let commit = async {
                let request = proof_commit_request(&row, now)?;
                super::verification::commit_in_transaction(self, &request, tx.begin().await?).await
            }
            .await;
            // A malformed stored request is terminal for this job. Let storage
            // failures propagate so a later pass can retry the entire transaction.
            match commit {
                Ok(receipt) => result["commit"] = json!(receipt),
                Err(DataError::Conflict(message) | DataError::Decode(message)) => {
                    ok = false;
                    result = json!({"errors":[message],"retryable":false});
                }
                Err(error) => return Err(error),
            }
        }
        result["ok"] = json!(ok);
        let status = if ok { "DONE" } else { "FAILED" };
        sqlx::query("UPDATE submission_attempts a SET state=$2, updated_at=$3 FROM public_verification_jobs p
            WHERE p.job_id=$1 AND (a.operation,a.member_id,a.agent_id,a.node_id,a.lease_epoch,a.submission_id,a.request_digest)
            =(p.operation,p.member_id,p.agent_id,p.node_id,p.lease_epoch,p.submission_id,p.request_digest)")
            .bind(job)
        .bind(status)
        .bind(now).execute(&mut *tx).await?;
        sqlx::query("UPDATE public_verification_jobs SET status=$2,result_json=$3,runner=NULL,runner_expires_at=NULL WHERE job_id=$1")
            .bind(job)
        .bind(status)
        .bind(result.to_string()).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(true)
    }
}
