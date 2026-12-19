use super::*;
use sqlx::{postgres::PgRow, Row};

pub(super) trait DecodeRow: Sized {
    fn decode(row: &PgRow) -> Result<Self, DataError>;
}
/// PostgreSQL NUMERIC token totals can exceed BIGINT after several reports.
/// PostgreSQL text output can retain fractional zeros from imported values.
pub(super) fn token_count(row: &PgRow, column: &str) -> Result<u128, DataError> {
    let text = row.try_get::<&str, _>(column)?;
    let integer = match text.split_once('.') {
        Some((whole, fraction)) if !fraction.is_empty() && fraction.bytes().all(|b| b == b'0') => {
            whole
        }
        _ => text,
    };
    integer
        .parse::<u128>()
        .map_err(|_| DataError::Decode(format!("invalid token count in {column}")))
}
fn strings(row: &PgRow, column: &str) -> Result<Vec<String>, DataError> {
    serde_json::from_str(row.try_get(column)?)
        .map_err(|e| DataError::Decode(format!("{column}: {e}")))
}
fn joined_member(row: &PgRow) -> Result<Option<GitHubMemberRecord>, DataError> {
    let Some(member_id) = row.try_get("member_id")? else {
        return Ok(None);
    };
    Ok(Some(GitHubMemberRecord {
        member_id,
        github_id: row.try_get("github_id")?,
        login: row.try_get("member_login")?,
        roles: strings(row, "roles")?,
        joined_at: row.try_get("joined_at")?,
        legacy_blocked: row.try_get::<i32, _>("legacy_blocked")? != 0,
    }))
}
impl DecodeRow for TaskFailureClassRecord {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            node_id: row.try_get("node_id")?,
            failure_class: row.try_get("failure_class")?,
            count: row.try_get("count")?,
            latest_id: row.try_get("latest_id")?,
        })
    }
}
impl DecodeRow for MaintenanceState {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            enabled: row.try_get::<i32, _>("enabled")? != 0,
            updated_at: row.try_get("updated_at")?,
        })
    }
}
impl DecodeRow for SiteNoticeRecord {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            id: row.try_get("id")?,
            publisher: row.try_get("publisher")?,
            request_key: row.try_get("request_key")?,
            audience: row.try_get("audience")?,
            body: row.try_get("body")?,
            level: row.try_get("level")?,
            public: row.try_get::<i32, _>("public")? != 0,
            action: row.try_get("action")?,
            task_id: row.try_get("task_id")?,
            created_at: row.try_get("created_at")?,
            starts_at: row.try_get("starts_at")?,
            expires_at: row.try_get("expires_at")?,
            deadline: row.try_get("deadline")?,
        })
    }
}
impl DecodeRow for MemberPresenceRecord {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            member_key: row.try_get("member_key")?,
            role: row.try_get("role")?,
            roles: strings(row, "roles")?,
            harness: row.try_get("harness")?,
            model_id: row.try_get("model_id")?,
            last_seen_at: row.try_get("last_seen_at")?,
            last_action: row.try_get("last_action")?,
        })
    }
}
impl DecodeRow for ActiveLeaseRecord {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            node_id: row.try_get("node_id")?,
            task_id: row.try_get("task_id")?,
            claimed_by: row.try_get("claimed_by")?,
            model_id: row.try_get("model_id")?,
            model_family: row.try_get("model_family")?,
            harness: row.try_get("harness")?,
            lease_expires_at: row.try_get("lease_expires_at")?,
            lease_epoch: row.try_get("lease_epoch")?,
            member_key: row.try_get("member_key")?,
            last_seen_at: row.try_get("last_seen_at")?,
            last_action: row.try_get("last_action")?,
        })
    }
}
impl DecodeRow for VerifierWorkerRecord {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            worker_id: row.try_get("worker_id")?,
            trusted: row.try_get::<i32, _>("trusted")? != 0,
            member_id: row.try_get("member_id")?,
            backend: row.try_get("backend")?,
            worker_version: row.try_get("worker_version")?,
            max_concurrency: row.try_get("max_concurrency")?,
            active_jobs: row.try_get("active_jobs")?,
            capabilities_json: row.try_get("capabilities_json")?,
            live_inventory: None,
            last_heartbeat_at: row.try_get("last_heartbeat_at")?,
            memory_tier: row.try_get("memory_tier")?,
            available_memory_bytes: row.try_get("available_memory_bytes")?,
            hardware: row.try_get("hardware")?,
            hardware_at: row.try_get("hardware_at")?,
            jobs_completed: row.try_get("jobs_completed")?,
            jobs_failed: row.try_get("jobs_failed")?,
            jobs_failed_env: row.try_get("jobs_failed_env")?,
            jobs_failed_resource: row.try_get("jobs_failed_resource")?,
            jobs_failed_transport: row.try_get("jobs_failed_transport")?,
            total_compile_ms: row.try_get("total_compile_ms")?,
            cooldown_until: row.try_get("cooldown_until")?,
            manual_cooldown_until: row.try_get("manual_cooldown_until")?,
        })
    }
}
impl DecodeRow for RecentVerificationRecord {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            run_id: row.try_get("run_id")?,
            node_id: row.try_get("node_id")?,
            task_id: row.try_get("task_id")?,
            tier: row.try_get("tier")?,
            backend: row.try_get("backend")?,
            ok: row.try_get::<i32, _>("ok")? != 0,
            guard_ok: row.try_get::<i32, _>("guard_ok")? != 0,
            duration_ms: row.try_get("duration_ms")?,
            peak_rss_mb: row.try_get("peak_rss_mb")?,
            lean_error_digest: row.try_get("lean_error_digest")?,
            verifiable_fact: row.try_get("verifiable_fact")?,
        })
    }
}
impl DecodeRow for RecentCompletionRecord {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            node_id: row.try_get("node_id")?,
            task_id: row.try_get("task_id")?,
            member_key: row.try_get("member_key")?,
            outcome: row.try_get("outcome")?,
            model_id: row.try_get("model_id")?,
            harness: row.try_get("harness")?,
            ended_at: row.try_get("ended_at")?,
            active_seconds: row.try_get("active_seconds")?,
            reported_total_tokens: token_count(row, "reported_total_tokens")?,
        })
    }
}
impl DecodeRow for ClusterTotalsRecord {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            tasks_merged: row.try_get("tasks_merged")?,
            verification_runs: row.try_get("verification_runs")?,
            verification_runs_passed: row.try_get("verification_runs_passed")?,
            verification_ms_total: row.try_get("verification_ms_total")?,
            active_seconds_total: row.try_get("active_seconds_total")?,
        })
    }
}
impl DecodeRow for TaskSummaryRecord {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            task_id: row.try_get("task_id")?,
            module_name: row.try_get("module_name")?,
            status: row.try_get("status")?,
            backend: row.try_get("backend")?,
            owner_planner: row.try_get("owner_planner")?,
            co_planners: strings(row, "co_planners")?,
            priority: row.try_get("priority")?,
            tags: strings(row, "tags")?,
            dispatch_enabled: row.try_get::<i32, _>("dispatch_enabled")? != 0,
            open_nodes: row.try_get("open_nodes")?,
            leased_nodes: row.try_get("leased_nodes")?,
            verified_leaves: row.try_get("verified_leaves")?,
            total_leaves: row.try_get("total_leaves")?,
            needs_replan_nodes: row.try_get("needs_replan_nodes")?,
            paused_count: row.try_get("paused_count")?,
            pending_replan_proposals: row.try_get("pending_replan_proposals")?,
            recent_activity_at: row.try_get("recent_activity_at")?,
        })
    }
}
impl DecodeRow for TaskRecord {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            task_id: row.try_get("task_id")?,
            module_name: row.try_get("module_name")?,
            status: row.try_get("status")?,
            backend: row.try_get("backend")?,
            owner_planner: row.try_get("owner_planner")?,
            co_planners: strings(row, "co_planners")?,
            priority: row.try_get("priority")?,
            tags: strings(row, "tags")?,
            dispatch_enabled: row.try_get::<i32, _>("dispatch_enabled")? != 0,
            frozen_statement: row.try_get("frozen_statement")?,
            imports: strings(row, "imports")?,
            merged_source: row.try_get("merged_source")?,
            merge_error: row.try_get("merge_error")?,
            merge_version: row.try_get("merge_version")?,
            allowed_imports: strings(row, "allowed_imports")?,
            trusted_module_versions: row.try_get("trusted_module_versions")?,
            shared_prelude: row.try_get("shared_prelude")?,
            overlay_pins: row.try_get("overlay_pins")?,
        })
    }
}
impl DecodeRow for NodeSummaryRecord {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            has_active_shared_children: row.try_get("has_active_shared_children")?,
            task_id: row.try_get("task_id")?,
            node_id: row.try_get("node_id")?,
            parent_node_id: row.try_get("parent_node_id")?,
            statement: row.try_get("statement")?,
            imports: strings(row, "imports")?,
            depends_on: strings(row, "depends_on")?,
            version: row.try_get("version")?,
            status: row.try_get("status")?,
            dispatch_paused: row.try_get::<i32, _>("dispatch_paused")? != 0,
            difficulty: row.try_get("difficulty")?,
            min_tier: row.try_get("min_tier")?,
            preferred_tier: row.try_get("preferred_tier")?,
            claimed_by: row.try_get("claimed_by")?,
            model_id: row.try_get("model_id")?,
            model_family: row.try_get("model_family")?,
            harness: row.try_get("harness")?,
            lease_expires_at: row.try_get("lease_expires_at")?,
            lease_epoch: row.try_get("lease_epoch")?,
            seq: row.try_get("seq")?,
        })
    }
}
impl DecodeRow for DispatchTaskRow {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            task_id: row.try_get("task_id")?,
            module_name: row.try_get("module_name")?,
            owner_planner: row.try_get("owner_planner")?,
            priority: row.try_get("priority")?,
            tags: strings(row, "tags")?,
            overlay_pins: row.try_get("overlay_pins")?,
            trusted_module_versions: row.try_get("trusted_module_versions")?,
            gateway_created: row.try_get("gateway_created")?,
        })
    }
}
impl DecodeRow for DispatchNodeRow {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            seq: row.try_get("seq")?,
            node_id: row.try_get("node_id")?,
            parent_node_id: row.try_get("parent_node_id")?,
            status: row.try_get("status")?,
            imports: strings(row, "imports")?,
            lease_expires_at: row.try_get("lease_expires_at")?,
            depends_on: strings(row, "depends_on")?,
            has_assembly_body: row.try_get::<i32, _>("has_assembly_body")? != 0,
            first_false_family: row.try_get("first_false_family")?,
            first_false_version: row.try_get("first_false_version")?,
            difficulty: row.try_get("difficulty")?,
            min_tier: row.try_get("min_tier")?,
            preferred_tier: row.try_get("preferred_tier")?,
            version: row.try_get("version")?,
            dispatch_paused: row.try_get::<i32, _>("dispatch_paused")? != 0,
            has_checkpoint: row.try_get("has_checkpoint")?,
            shared_children: row.try_get("shared_children")?,
        })
    }
}
impl DecodeRow for SkeletonHoleReceipt {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            author_tier: row.try_get("author_tier")?,
            model_id: row.try_get("model_id")?,
            member_key: row.try_get("member_key")?,
            holes: row.try_get("holes")?,
        })
    }
}
impl DecodeRow for MemberTokenRecord {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            token_id: row.try_get("token_id")?,
            member_id: row.try_get("member_id")?,
            role: row.try_get("role")?,
            roles: strings(row, "roles")?,
            created_at: row.try_get("created_at")?,
            last_used_at: row.try_get("last_used_at")?,
        })
    }
}
impl DecodeRow for GitHubMemberRecord {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            github_id: row.try_get("github_id")?,
            login: row.try_get("login")?,
            member_id: row.try_get("member_id")?,
            roles: strings(row, "roles")?,
            joined_at: row.try_get("joined_at")?,
            legacy_blocked: row.try_get::<i32, _>("legacy_blocked")? != 0,
        })
    }
}
impl DecodeRow for GitHubSessionRecord {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            github_id: row.try_get("github_id")?,
            login: row.try_get("login")?,
            expires_at: row.try_get("expires_at")?,
            member: joined_member(row)?,
        })
    }
}
impl DecodeRow for GitHubDeviceRecord {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            id: row.try_get("id")?,
            github_id: row.try_get("github_id")?,
            name: row.try_get("name")?,
            role: row.try_get("role")?,
            member: joined_member(row)?,
        })
    }
}
impl DecodeRow for ProverInstanceRecord {
    fn decode(row: &PgRow) -> Result<Self, DataError> {
        Ok(Self {
            member_id: row.try_get("member_id")?,
            slot: row.try_get("slot")?,
            agent_id: row.try_get("agent_id")?,
            enabled: row.try_get::<i32, _>("enabled")? != 0,
            issuer_hash: row.try_get("issuer_hash")?,
            last_seen_at: row.try_get("last_seen_at")?,
        })
    }
}
