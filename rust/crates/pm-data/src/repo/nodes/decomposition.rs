//! Atomic parent -> child proof decomposition (`pm-data::repo::nodes::decomposition`).
//!
//! Enforces the global acyclic lock-ordering invariant (`nodes (asc) -> tasks`):
//! - Locks `{parent} U shared_child_ids` in strictly ascending `node_id` order.
//! - When adding `node_edges` (`!unique_shared.is_empty()`), subsequently locks the
//!   single `tasks` row (`FOR UPDATE`) before executing the recursive CTE DAG cycle
//!   check, eliminating concurrent 4-node cycle races under PG READ COMMITTED.
//! - Enforces `hole_dependencies` subset validation against parent `depends_on` and
//!   full `keep_hole` lease governance (`GOLDBACH_STANDBY`, `GLOBAL_SCHEDULE`,
//!   `prover_instances` draining/concurrency, `max_active_leases_per_member`, and
//!   `KEEP_TIER_CHANGED`).

use super::runner;
use super::{
    capped_expiry, check_receipt_replay, current_schedule_policy, decode_claimed_lease,
    decode_json_vec, insert_receipt_with_kept, schedule_permits_task, ReceiptKey, CAS_CLAIM_NODE,
    CLOSE_SESSION_ON_TERMINAL, INSERT_CONTRIBUTION_SESSION,
};
use crate::{notify::emit_notify, DataError, PgRepositories};
use pm_domain::*;
use serde_json::json;
use sqlx::Row;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

struct LockedDecompRow {
    task_id: String,
    status: String,
    version: i32,
    lease_epoch: i32,
    claimed_by: Option<String>,
    lease_expires_at: Option<f64>,
    depends_on: Vec<String>,
    min_tier: Option<String>,
    model_id: String,
    model_family: String,
    harness: String,
    harness_version: String,
}

pub(super) async fn commit_decomposition(
    repo: &PgRepositories,
    req: &CommitDecompositionRequest,
) -> Result<CommitDecompositionOutcome, DataError> {
    let started = Instant::now();
    let mut request = req.clone();
    loop {
        let (job_id, epoch, version) = match attempt(repo, &request).await? {
            Attempt::Committed(outcome) => return Ok(*outcome),
            Attempt::Pending {
                job_id,
                epoch,
                version,
            } => (job_id, epoch, version),
        };
        // No open transaction or pooled connection during compilation.
        request.lease_epoch = Some(epoch);
        request.expected_version = Some(version);
        let mut delay = std::time::Duration::from_millis(250);
        loop {
            if started.elapsed().as_secs() >= 20 {
                return Err(DataError::Unavailable(format!(
                    "glue verification pending (job_id={job_id}, lease_epoch={epoch}). Retry with the original parameters and submission_id"
                )));
            }
            let remaining = std::time::Duration::from_secs(20).saturating_sub(started.elapsed());
            tokio::time::sleep(delay.min(remaining)).await;
            delay = (delay * 2).min(std::time::Duration::from_secs(2));
            let pending: bool = sqlx::query_scalar(
                "SELECT status IN ('QUEUED','CLAIMED') FROM verification_jobs WHERE job_id=$1",
            )
            .bind(&job_id)
            .fetch_one(repo.pool.pool())
            .await?;
            if !pending {
                break;
            }
        }
        request.now = req.now + started.elapsed().as_secs_f64();
        // Re-acquire the graph locks and rebuild the obligation before committing.
    }
}

enum Attempt {
    Committed(Box<CommitDecompositionOutcome>),
    Pending {
        job_id: String,
        epoch: i32,
        version: i32,
    },
}

async fn attempt(
    repo: &PgRepositories,
    req: &CommitDecompositionRequest,
) -> Result<Attempt, DataError> {
    let started = Instant::now();
    let mut tx = repo.pool.begin_read_write().await?;

    // A retained child is a new lease. Fence against removal before locking
    // nodes so its cleanup cannot miss a concurrent parent-to-child transfer.
    let removed = req.keep_child_id.is_some()
        && crate::oauth::member_removed(&mut tx, &req.member_key).await?;

    if req.keep_child_id.is_some() && req.max_active_leases_per_member.is_some() {
        super::member_quota::lock_member(&mut tx, &req.member_key).await?;
    }

    // 1. Acquire ALL involved node row locks in strictly ascending `node_id` order.
    let mut lock_set = BTreeSet::new();
    lock_set.insert(req.parent_node_id.clone());
    for shared_id in &req.shared_child_ids {
        lock_set.insert(shared_id.clone());
    }
    let ordered_ids: Vec<String> = lock_set.into_iter().collect();
    let locked_rows = sqlx::query(LOCK_NODES_FOR_DECOMPOSITION)
        .bind(ordered_ids.as_slice())
        .fetch_all(&mut *tx)
        .await?;

    let mut locked_map = BTreeMap::new();
    for row in locked_rows {
        let nid: String = row.try_get("node_id")?;
        let depends_raw: String = row.try_get("depends_on")?;
        locked_map.insert(
            nid,
            LockedDecompRow {
                task_id: row.try_get("task_id")?,
                status: row.try_get("status")?,
                version: row.try_get("version")?,
                lease_epoch: row.try_get("lease_epoch")?,
                claimed_by: row.try_get("claimed_by")?,
                lease_expires_at: row.try_get("lease_expires_at")?,
                depends_on: decode_json_vec(&depends_raw)?,
                min_tier: row.try_get("min_tier")?,
                model_id: row.try_get("model_id")?,
                model_family: row
                    .try_get::<Option<String>, _>("model_family")?
                    .unwrap_or_else(|| "unknown".into()),
                harness: row
                    .try_get::<Option<String>, _>("harness")?
                    .unwrap_or_else(|| "unknown".into()),
                harness_version: row.try_get("harness_version")?,
            },
        );
    }

    let Some(parent) = locked_map.get(&req.parent_node_id) else {
        return Err(DataError::NotFound(format!("node {}", req.parent_node_id)));
    };

    // 2. Check disconnect-replay receipt BEFORE lease status check so retries after
    //    DECOMPOSED transition replay cleanly.
    if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
        let receipt_key = ReceiptKey {
            operation: &req.operation,
            member_id: &req.member_key,
            agent_id: &req.agent_id,
            node_id: &req.parent_node_id,
            lease_epoch: req.lease_epoch.unwrap_or(parent.lease_epoch),
            submission_id: sub_id,
        };
        if let Some(cached_json) = check_receipt_replay(&mut tx, &receipt_key, digest).await? {
            let mut replayed: CommitDecompositionOutcome = serde_json::from_str(&cached_json)
                .map_err(|e| DataError::Decode(format!("corrupt decomp receipt: {e}")))?;
            replayed.replayed = true;
            tx.commit().await?;
            return Ok(Attempt::Committed(Box::new(replayed)));
        }
    }

    if removed {
        return Err(DataError::Conflict("member removed".into()));
    }

    // 3. Enforce strict parent lease CAS & pending counterexample guard.
    if parent.status != "LEASED"
        || parent.claimed_by.as_deref() != Some(req.agent_id.as_str())
        || !parent.lease_expires_at.is_some_and(|exp| exp > req.now)
        || req.lease_epoch.is_some_and(|e| e != parent.lease_epoch)
        || req.expected_version.is_some_and(|v| v != parent.version)
    {
        return Err(DataError::Conflict(
            "stale, expired, or mismatched lease for decomposition".into(),
        ));
    }

    let pending_ce: bool = sqlx::query_scalar(HAS_PENDING_COUNT_COUNTEREXAMPLE)
        .bind(&req.parent_node_id)
        .bind(parent.version)
        .fetch_one(&mut *tx)
        .await?;
    if pending_ce {
        return Err(DataError::Conflict(
            "review pending count counterexamples before splitting this node version".into(),
        ));
    }

    // 4. For `submit_skeleton`, hole_dependencies may only reference parent's declared depends_on.
    if req.operation == "submit_skeleton" {
        let allowed_deps: BTreeSet<&str> = parent.depends_on.iter().map(String::as_str).collect();
        for child in &req.children {
            for dep in &child.depends_on {
                if !allowed_deps.contains(dep.as_str()) {
                    return Err(DataError::Conflict(
                        "hole_dependencies may only select the parent's declared depends_on IDs"
                            .into(),
                    ));
                }
            }
        }
    }

    // 5. Validate shared children and serialize DAG topology mutations on `tasks` row
    //    (strict global lock order: `nodes (asc) -> tasks`) to eliminate 4-node cycle races.
    let mut unique_shared: Vec<String> = Vec::new();
    let mut seen_shared = BTreeSet::new();
    for shared_id in &req.shared_child_ids {
        if !seen_shared.insert(shared_id.clone()) {
            continue;
        }
        if shared_id == &req.parent_node_id {
            return Err(DataError::Conflict(
                "cannot reference parent node as its own shared child".into(),
            ));
        }
        let Some(shared_row) = locked_map.get(shared_id) else {
            return Err(DataError::NotFound(format!("shared child {shared_id}")));
        };
        if shared_row.task_id != parent.task_id {
            return Err(DataError::Conflict(format!(
                "shared child {shared_id} belongs to a different task"
            )));
        }
        if shared_row.status == "PRUNED" {
            return Err(DataError::Conflict(format!(
                "shared child {shared_id} is PRUNED"
            )));
        }
        unique_shared.push(shared_id.clone());
    }

    if !unique_shared.is_empty() {
        let _: String =
            sqlx::query_scalar("SELECT task_id FROM tasks WHERE task_id = $1 FOR UPDATE")
                .bind(&parent.task_id)
                .fetch_one(&mut *tx)
                .await?;

        let creates_cycle: bool = sqlx::query_scalar(SHARED_CHILDREN_CREATE_CYCLE)
            .bind(&req.parent_node_id)
            .bind(&parent.task_id)
            .bind(unique_shared.as_slice())
            .fetch_one(&mut *tx)
            .await?;
        if creates_cycle {
            return Err(DataError::Conflict(
                "shared_child_ids would introduce a DAG cycle".into(),
            ));
        }
    }

    let mut parent_imports = req.parent_imports.clone();
    if repo.native_verification {
        let children: Vec<_> = req
            .children
            .iter()
            .map(|child| (child.node_id.clone(), child.statement.clone()))
            .collect();
        let obligation = runner::obligation(
            &mut tx,
            &req.parent_node_id,
            &req.glue_proof,
            &req.glue_helpers,
            &req.parent_imports,
            &children,
            &unique_shared,
        )
        .await?;
        let allowed: String =
            sqlx::query_scalar("SELECT allowed_imports FROM tasks WHERE task_id=$1")
                .bind(&parent.task_id)
                .fetch_one(&mut *tx)
                .await?;
        let allowed = decode_json_vec(&allowed)?;
        let mut ids = BTreeSet::new();
        for child in &req.children {
            if !ids.insert(&child.node_id)
                || child.node_id == req.parent_node_id
                || seen_shared.contains(&child.node_id)
                || parent.depends_on.contains(&child.node_id)
            {
                return Err(DataError::Conflict("duplicate or shadowed child".into()));
            }
            if child
                .imports
                .iter()
                .any(|m| !allowed.contains(m) && !obligation.imports.contains(m))
            {
                return Err(DataError::Conflict("child import is not allowed".into()));
            }
        }
        if let Some(job_id) =
            verify_glue(&mut tx, &repo.notify_channel, req, parent, &obligation).await?
        {
            tx.commit().await?;
            return Ok(Attempt::Pending {
                job_id,
                epoch: parent.lease_epoch,
                version: parent.version,
            });
        }
        parent_imports = obligation.imports;
    }

    // 6. Insert new children, shared edges, and transition parent to DECOMPOSED.
    let mut seen_children = BTreeSet::new();
    let mut child_effective_tiers: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut child_outcomes = Vec::with_capacity(req.children.len());
    for child in &req.children {
        if !seen_children.insert(child.node_id.clone()) {
            return Err(DataError::Conflict(format!(
                "duplicate child node_id {}",
                child.node_id
            )));
        }
        let child_min_tier = if child.difficulty == "hard" && child.min_tier.is_none() {
            parent.min_tier.clone()
        } else {
            child.min_tier.clone()
        };
        let imports_json = serde_json::to_string(&child.imports)
            .map_err(|e| DataError::Decode(format!("encode child imports: {e}")))?;
        let deps_json = serde_json::to_string(&child.depends_on)
            .map_err(|e| DataError::Decode(format!("encode child depends_on: {e}")))?;
        let hyp_json = serde_json::to_string(&child.hypothesis_changes)
            .map_err(|e| DataError::Decode(format!("encode hypothesis_changes: {e}")))?;

        let inserted: Option<String> = sqlx::query_scalar(INSERT_CHILD_NODE)
            .bind(&child.node_id)
            .bind(&parent.task_id)
            .bind(&req.parent_node_id)
            .bind(&child.statement)
            .bind(&imports_json)
            .bind(&deps_json)
            .bind(&child.difficulty)
            .bind(&child_min_tier)
            .bind(&child.preferred_tier)
            .bind(&hyp_json)
            .bind(&child.planner_guidance)
            .fetch_optional(&mut *tx)
            .await?;
        if inserted.is_none() {
            return Err(DataError::Conflict(format!(
                "child node {} already exists",
                child.node_id
            )));
        }
        child_effective_tiers.insert(child.node_id.clone(), child_min_tier);
        child_outcomes.push(DecomposedChildOutcome {
            node_id: child.node_id.clone(),
            hole_name: child.hole_name.clone(),
            leaf_check: "UNVERIFIED".into(),
        });
    }

    for shared_id in &unique_shared {
        sqlx::query(INSERT_SHARED_NODE_EDGE)
            .bind(&parent.task_id)
            .bind(&req.parent_node_id)
            .bind(shared_id)
            .execute(&mut *tx)
            .await?;
    }

    let parent_imports_json = serde_json::to_string(&parent_imports)
        .map_err(|e| DataError::Decode(format!("encode parent imports: {e}")))?;
    let updated_parent = sqlx::query(DECOMPOSE_PARENT_NODE)
        .bind(&parent_imports_json)
        .bind(&req.glue_proof)
        .bind(&req.glue_helpers)
        .bind(&req.agent_id)
        .bind(&req.parent_node_id)
        .bind(parent.lease_epoch)
        .bind(parent.version)
        .execute(&mut *tx)
        .await?;
    if updated_parent.rows_affected() != 1 {
        return Err(DataError::Conflict(
            "concurrent parent mutation during commit_decomposition".into(),
        ));
    }

    let total_tokens =
        super::effective_total_tokens(req.input_tokens, req.output_tokens, req.total_tokens);
    sqlx::query(CLOSE_SESSION_ON_TERMINAL)
        .bind("DECOMPOSED")
        .bind(req.now)
        .bind(req.input_tokens.max(0))
        .bind(req.output_tokens.max(0))
        .bind(total_tokens)
        .bind(&req.parent_node_id)
        .bind(parent.lease_epoch)
        .execute(&mut *tx)
        .await?;

    // 7. Optional atomic `keep_hole` child lease with full lease governance.
    let mut kept_claim = None;
    let mut keep_status = None;
    let mut keep_reason = None;
    if let Some(ref keep_id) = req.keep_child_id {
        if !seen_children.contains(keep_id) {
            return Err(DataError::Conflict(format!(
                "keep_child_id {keep_id} is not among created children"
            )));
        }
        let policy = current_schedule_policy(&mut tx, req.now).await?;
        let task_status: String = sqlx::query_scalar("SELECT status FROM tasks WHERE task_id = $1")
            .bind(&parent.task_id)
            .fetch_one(&mut *tx)
            .await?;
        // Soft blockers that respect `keep_fallback` (`rollback` vs `open`),
        // matching `proofmesh/service.py:4584-4608`.
        let mut soft_blocker: Option<&'static str> = if task_status == "GOLDBACH_STANDBY" {
            Some("GOLDBACH_STANDBY")
        } else if !schedule_permits_task(&policy, &parent.task_id) {
            Some("GLOBAL_SCHEDULE")
        } else {
            None
        };

        // Check model tier eligibility against kept child's effective `min_tier`.
        if soft_blocker.is_none() && !req.allowed_tiers.is_empty() {
            if let Some(Some(req_tier)) = child_effective_tiers.get(keep_id) {
                if !req.allowed_tiers.iter().any(|t| t == req_tier) {
                    soft_blocker = Some("KEEP_TIER_CHANGED");
                }
            }
        }

        if let Some(reason) = soft_blocker {
            if req.keep_fallback == "rollback" {
                return Err(DataError::Conflict(format!(
                    "{reason}: parent lease retained; retry without keep_hole or with \
                     keep_fallback=open"
                )));
            }
            keep_status = Some("OPEN".into());
            keep_reason = Some(reason.into());
        } else {
            // Hard lease governance checks aligned with `_lease_node` (`proofmesh/instances.py`
            // and `proofmesh/service.py:3456-3469`): roll back atomically on violation.
            let inst_enabled: Option<i32> =
                sqlx::query_scalar("SELECT enabled FROM prover_instances WHERE agent_id = $1")
                    .bind(&req.agent_id)
                    .fetch_optional(&mut *tx)
                    .await?;
            if let Some(enabled) = inst_enabled {
                if enabled == 0 {
                    return Err(DataError::Conflict(
                        "INSTANCE_STOPPING: Prover instance is stopping".into(),
                    ));
                }
                let busy: bool = sqlx::query_scalar(INSTANCE_HAS_ACTIVE_LEASE)
                    .bind(&req.agent_id)
                    .bind(req.now)
                    .fetch_one(&mut *tx)
                    .await?;
                if busy {
                    return Err(DataError::Conflict(
                        "INSTANCE_BUSY: Prover instance already has a task".into(),
                    ));
                }
            }

            if let Some(limit) = req.max_active_leases_per_member {
                super::member_quota::check_locked_limit(&mut tx, &req.member_key, limit, req.now)
                    .await?;
            }

            let raw_expiry = req.now + req.lease_ttl_seconds.max(1.0);
            let lease_expires_at = capped_expiry(&policy, &parent.task_id, raw_expiry);
            let init_deadline = if req.initial_activity_ttl_seconds > 0.0 {
                Some((req.now + req.initial_activity_ttl_seconds).min(lease_expires_at))
            } else {
                None
            };
            let claimed_row = sqlx::query(CAS_CLAIM_NODE)
                .bind(&req.agent_id)
                .bind(&parent.model_id)
                .bind(&parent.model_family)
                .bind(&parent.harness)
                .bind(&parent.harness_version)
                .bind(lease_expires_at)
                .bind(init_deadline)
                .bind(keep_id)
                .bind(1_i32)
                .bind(0_i32)
                .fetch_optional(&mut *tx)
                .await?;
            let Some(claimed_row) = claimed_row else {
                return Err(DataError::Conflict("kept child could not be leased".into()));
            };
            let lease = decode_claimed_lease(&claimed_row)?;
            sqlx::query(INSERT_CONTRIBUTION_SESSION)
                .bind(&lease.task_id)
                .bind(&lease.node_id)
                .bind(lease.version)
                .bind(lease.lease_epoch)
                .bind(&req.agent_id)
                .bind(&req.member_key)
                .bind(&parent.model_id)
                .bind(&parent.model_family)
                .bind(&parent.harness)
                .bind(&parent.harness_version)
                .bind(req.now)
                .execute(&mut *tx)
                .await?;
            kept_claim = Some(lease);
        }
    }

    let outcome = CommitDecompositionOutcome {
        node_id: req.parent_node_id.clone(),
        task_id: parent.task_id.clone(),
        version: parent.version,
        lease_epoch: parent.lease_epoch,
        status: "DECOMPOSED".into(),
        children: child_outcomes,
        shared_child_ids: unique_shared,
        kept_claim,
        keep_status,
        keep_reason,
        replayed: false,
    };

    if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
        let encoded = serde_json::to_string(&outcome)
            .map_err(|e| DataError::Decode(format!("encode decomposition receipt: {e}")))?;
        let receipt_key = ReceiptKey {
            operation: &req.operation,
            member_id: &req.member_key,
            agent_id: &req.agent_id,
            node_id: &req.parent_node_id,
            lease_epoch: parent.lease_epoch,
            submission_id: sub_id,
        };
        let kept_meta = outcome
            .kept_claim
            .as_ref()
            .map(|c| (c.node_id.as_str(), c.lease_epoch));
        insert_receipt_with_kept(&mut tx, &receipt_key, digest, &encoded, kept_meta).await?;
    }

    emit_notify(
        &mut tx,
        &repo.notify_channel,
        &format!("node_decomposed:{}", req.parent_node_id),
    )
    .await?;
    tx.commit().await?;
    if tracing::enabled!(target: CHECKPOINT_TARGET, tracing::Level::INFO) {
        let kept_node_id = outcome.kept_claim.as_ref().map(|c| c.node_id.as_str());
        let ev = CheckpointEvent::new("data", "prover_mcp", "mcp.decompose.done")
            .outcome(CheckpointOutcome::Ok)
            .elapsed_ms(started.elapsed().as_secs_f64() * 1000.0)
            .task_id(Some(outcome.task_id.as_str()))
            .node_id(Some(outcome.node_id.as_str()))
            .lease_epoch(Some(outcome.lease_epoch))
            .submission_id(req.submission_id.as_deref())
            .member_id(Some(req.member_key.as_str()))
            .transition(Some("LEASED"), Some("DECOMPOSED"))
            .detail_kv("operation", json!(req.operation))
            .detail_kv("children_count", json!(outcome.children.len()))
            .detail_kv("shared_count", json!(outcome.shared_child_ids.len()))
            .detail_kv("kept_node_id", json!(kept_node_id))
            .detail_kv("keep_status", json!(outcome.keep_status))
            .detail_kv("keep_reason", json!(outcome.keep_reason));
        tracing::info!(
            target: CHECKPOINT_TARGET,
            checkpoint_json = %ev.to_json_line()
        );
    }
    Ok(Attempt::Committed(Box::new(outcome)))
}

/// Called under the parent lock. Concurrent requests reuse an existing
/// execution only when the lease, request and generated Lean input agree.
async fn verify_glue(
    db: &mut sqlx::PgConnection,
    channel: &str,
    req: &CommitDecompositionRequest,
    parent: &LockedDecompRow,
    obligation: &runner::Obligation,
) -> Result<Option<String>, DataError> {
    let id = req.submission_id.as_deref().unwrap_or("implicit");
    let digest = req.request_digest.as_deref().unwrap_or_default();
    let previous = sqlx::query(
        "SELECT job_id,status,attempts,result_json,submission_request_digest,
        source,source_sha256,expected_signature,audit_target,required_imports,required_modules
        FROM verification_jobs
        WHERE submission_operation=$1 AND submission_member_id=$2 AND submission_agent_id=$3
          AND node_id=$4 AND submission_lease_epoch=$5 AND submission_id=$6
          AND kind='L1' AND backend='lean' AND trust_tier='AUTHORITATIVE' AND allow_sorry=0
          AND starts_with(job_id,'native_')
        ORDER BY seq DESC LIMIT 1",
    )
    .bind(&req.operation)
    .bind(&req.member_key)
    .bind(&req.agent_id)
    .bind(&req.parent_node_id)
    .bind(parent.lease_epoch)
    .bind(id)
    .fetch_optional(&mut *db)
    .await?;
    if let Some(row) = previous {
        let same_request = row.try_get::<&str, _>("submission_request_digest")? == digest;
        if !same_request && req.submission_id.is_some() {
            return Err(DataError::Conflict(
                "submission_id reused with different content".into(),
            ));
        }
        let imports = decode_json_vec(row.try_get("required_imports")?)?;
        let builds = decode_json_vec(row.try_get("required_modules")?)?;
        // Completed jobs discard source. An old row without a digest is
        // reusable only while its original bytes are still available.
        let source = row.try_get::<&str, _>("source")?;
        let source_matches = match row.try_get::<Option<&str>, _>("source_sha256")? {
            Some(hash) => {
                use sha2::{Digest, Sha256};
                (source.is_empty() || source == obligation.source)
                    && hash == format!("{:x}", Sha256::digest(obligation.source.as_bytes()))
            }
            None => !source.is_empty() && source == obligation.source,
        };
        if same_request
            && source_matches
            && row.try_get::<&str, _>("expected_signature")? == obligation.signature
            && row.try_get::<&str, _>("audit_target")? == obligation.target
            && builds == obligation.required_modules
            // Pre-upgrade jobs stored only pins in both columns. Their source
            // still identifies every bare import, so keep their attempt budget.
            && (imports == obligation.required_imports || imports == builds)
        {
            let verdict = row
                .try_get::<Option<&str>, _>("result_json")?
                .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                .unwrap_or_default();
            match row.try_get::<&str, _>("status")? {
                "QUEUED" | "CLAIMED" => return Ok(Some(row.try_get("job_id")?)),
                "DONE" if runner::passed(&verdict) => return Ok(None),
                // The verifier owns execution retries and tier escalation. A FAILED
                // verdict may still describe a retryable error after exhausting the
                // budget. Only replace expired work that no worker ever attempted.
                "EXPIRED" if row.try_get::<i32, _>("attempts")? == 0 => (),
                "EXPIRED" => {
                    return Err(DataError::Conflict(
                        "glue verification expired after execution".into(),
                    ))
                }
                _ => {
                    return Err(DataError::Conflict(format!(
                        "glue verification failed: {}",
                        verdict["errors"]
                    )))
                }
            }
        } else if req.submission_id.is_some() {
            return Err(DataError::Conflict(
                "glue verification inputs changed since the original submission".into(),
            ));
        }
    }
    let id = runner::queue(
        db,
        obligation,
        runner::Submission {
            operation: &req.operation,
            member: &req.member_key,
            agent: &req.agent_id,
            node: &req.parent_node_id,
            epoch: parent.lease_epoch,
            id,
            digest,
            now: req.now,
        },
    )
    .await?;
    emit_notify(db, channel, &format!("verification_queued:{id}")).await?;
    Ok(Some(id))
}

const LOCK_NODES_FOR_DECOMPOSITION: &str = "
SELECT node_id, task_id, status, version, lease_epoch, claimed_by, lease_expires_at,
       depends_on, min_tier, model_id, model_family, harness, harness_version
FROM nodes
WHERE node_id = ANY($1)
ORDER BY node_id ASC
FOR UPDATE";

const HAS_PENDING_COUNT_COUNTEREXAMPLE: &str = "
SELECT EXISTS(
    SELECT 1 FROM negative_cache
    WHERE node_id = $1
      AND version = $2
      AND count_counterexample IS NOT NULL
      AND count_counterexample::jsonb ->> 'disposition' = 'PENDING'
)";

const SHARED_CHILDREN_CREATE_CYCLE: &str = "
WITH RECURSIVE ancestors(nid) AS (
    SELECT $1::text
    UNION
    SELECT p.parent_id
    FROM ancestors a
    JOIN (
        SELECT node_id AS child_id, parent_node_id AS parent_id
        FROM nodes
        WHERE task_id = $2 AND parent_node_id IS NOT NULL
        UNION
        SELECT child_id, parent_id
        FROM node_edges
        WHERE task_id = $2
    ) p ON p.child_id = a.nid
)
SELECT EXISTS(SELECT 1 FROM ancestors WHERE nid = ANY($3))";

const INSERT_CHILD_NODE: &str = "
INSERT INTO nodes(
    node_id, task_id, parent_node_id, statement, imports, depends_on,
    difficulty, min_tier, preferred_tier, hypothesis_changes, planner_guidance
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
ON CONFLICT (node_id) DO NOTHING
RETURNING node_id";

const INSERT_SHARED_NODE_EDGE: &str = "
INSERT INTO node_edges(task_id, parent_id, child_id)
VALUES ($1, $2, $3)
ON CONFLICT (task_id, parent_id, child_id) DO NOTHING";

const DECOMPOSE_PARENT_NODE: &str = "
UPDATE nodes
SET status = 'DECOMPOSED',
    imports = $1,
    verified_body = NULL,
    verified_helpers = '',
    glue_proof = $2,
    glue_helpers = $3,
    claimed_by = NULL,
    lease_expires_at = NULL,
    contributor = $4
WHERE node_id = $5 AND lease_epoch = $6 AND version = $7";

const INSTANCE_HAS_ACTIVE_LEASE: &str = "
SELECT EXISTS(
    SELECT 1 FROM nodes
    WHERE claimed_by = $1 AND status = 'LEASED' AND lease_expires_at > $2
)";
