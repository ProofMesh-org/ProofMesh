mod etag;

pub(super) use etag::python_json;
pub use etag::snapshot_etag;

use super::*;
use pm_domain::ClusterLiveRaw;

#[derive(Debug, Clone)]
pub struct LiveSnapshot {
    pub payload: Value,
    pub etag: String,
}

pub(super) struct Window {
    pub now: f64,
    pub started: f64,
    pub seconds: f64,
    pub public: bool,
    pub tasks_summary: bool,
    pub leaderboards: bool,
    pub viewer_member: Option<String>,
    pub admin: bool,
}

const SNAPSHOT_LAST_ACTION_BYTES: usize = 64;

/// Bound legacy/self-reported snapshot text so one stored presence or lease
/// row cannot amplify every live response. New writes are also validated at
/// the MCP boundary. Redact before clipping so a credential that crosses the
/// byte boundary is replaced as a whole instead of leaving a prefix fragment
/// that the later full-payload redaction can no longer match.
pub(super) fn clip_snapshot_text(raw: &str, max_bytes: usize, secrets: &[String]) -> String {
    let scrubbed = super::scrub(raw, secrets);
    let mut out = String::new();
    for ch in scrubbed.chars() {
        if ch.is_control() {
            continue;
        }
        if out.len() + ch.len_utf8() > max_bytes {
            break;
        }
        out.push(ch);
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

pub(super) struct ProjectContext {
    pub tier_snapshot: Arc<TierSnapshot>,
    pub runtime: RuntimeInfo,
    pub secrets: Arc<[String]>,
    pub presence: Arc<crate::presence::PresenceTracker>,
    pub verifier_pool_configured: bool,
    pub verifier_pool_sources_total: usize,
}

#[cfg(test)]
pub(super) fn project<R, S: SystemRepository>(
    svc: &LiveService<R, S>,
    raw: ClusterLiveRaw,
    tasks: Vec<Value>,
    window: Window,
    verifier_pool: Option<&verifiers::ExternalVerifierPoolSnapshot>,
) -> Result<Value, DomainError> {
    let (verifier_pool_configured, verifier_pool_sources_total) = svc.verifier_pool_source_meta();
    let ctx = ProjectContext {
        tier_snapshot: svc.tier_snapshot(),
        runtime: svc.runtime()?,
        secrets: Arc::clone(&svc.secrets),
        presence: Arc::clone(&svc.presence),
        verifier_pool_configured,
        verifier_pool_sources_total,
    };
    project_with_context(&ctx, raw, tasks, window, verifier_pool)
}

pub(super) fn project_with_context(
    ctx: &ProjectContext,
    raw: ClusterLiveRaw,
    tasks: Vec<Value>,
    window: Window,
    verifier_pool: Option<&verifiers::ExternalVerifierPoolSnapshot>,
) -> Result<Value, DomainError> {
    let tier_snapshot = &ctx.tier_snapshot;
    let secrets = ctx.secrets.as_ref();
    let (provers_value, prover_keys) = super::presence::provers_with_context(
        &ctx.presence,
        secrets,
        &raw,
        &window,
        &tier_snapshot.config,
    );
    let Window {
        now,
        started,
        seconds,
        public,
        tasks_summary,
        leaderboards,
        ..
    } = window;
    let runtime = &ctx.runtime;
    let mut planners = vec![];
    let mut planner_ids = BTreeSet::new();
    for p in &raw.presence {
        if super::presence::is_planner_presence(p) {
            planner_ids.insert(p.member_key.clone());
            planners.push(json!({"member":p.member_key,"roles":p.roles,"last_seen_at":p.last_seen_at,"last_action":clip_snapshot_text(&p.last_action, SNAPSHOT_LAST_ACTION_BYTES, secrets)}));
        }
    }
    let researchers = super::presence::canonical_researchers(&raw);
    let planner_count = planner_ids.difference(&researchers).count();
    let prover_count = prover_keys
        .iter()
        .filter(|m| !planner_ids.contains(*m) && !researchers.contains(*m))
        .count();
    let online_members = planner_ids
        .iter()
        .chain(prover_keys.iter())
        .chain(researchers.iter())
        .cloned()
        .collect();
    use super::contribution::Boards;
    let boards = match (leaderboards, public) {
        (false, _) => Boards::Omit,
        (true, true) => Boards::Public,
        (true, false) => Boards::Full,
    };
    let report = super::contribution::aggregate(
        &raw.contributions,
        &online_members,
        &tier_snapshot.config,
        boards,
    )?;
    let verifiers = super::verifiers::live_verifiers_summary(
        &runtime.verifier_mode,
        &runtime.backend,
        !public,
        verifier_pool,
        ctx.verifier_pool_configured,
        ctx.verifier_pool_sources_total,
        now,
    );
    // Keep the overview exact even when per-task rows are omitted.
    let mut task_status_counts = std::collections::BTreeMap::new();
    for task in &raw.tasks {
        *task_status_counts
            .entry(task.status.as_str())
            .or_insert(0usize) += 1;
    }
    let outcomes = json!({
        "task_status_counts":task_status_counts,
        "tasks_total":raw.tasks.len(),"tasks_merged":raw.totals.tasks_merged,
        "tasks_active":raw.tasks.iter().filter(|t|t.status=="ACTIVE").count(),
        "tasks_preflight_passed":raw.tasks.iter().filter(|t|t.status=="PREFLIGHT_PASSED").count(),
        "tasks_failed":raw.tasks.iter().filter(|t|t.status.ends_with("FAILED")).count(),
        "open_nodes":raw.tasks.iter().map(|t|t.open_nodes).sum::<i64>(),
        "leased_nodes":raw.tasks.iter().map(|t|t.leased_nodes).sum::<i64>(),
        "verified_leaves":report.outcomes["verified_leaves"],
        "needs_replan_nodes":raw.tasks.iter().map(|t|t.needs_replan_nodes).sum::<i64>(),
        "paused_count":raw.tasks.iter().map(|t|t.paused_count).sum::<i64>(),
        "accepted_decompositions":report.outcomes["accepted_decompositions"],"verified_lines":report.outcomes["verified_lines"],"assisted_handoffs":report.outcomes["assisted_handoffs"],
        "useful_replan_triggers":report.outcomes["useful_replan_triggers"],"pending_replan_proposals":raw.tasks.iter().map(|t|t.pending_replan_proposals).sum::<i64>(),
    });
    let completions: Vec<_> = raw
        .recent_completions
        .iter()
        .map(|c| {
            let mut row = json!({
                "node_id":c.node_id, "task_id":c.task_id, "outcome":c.outcome,
                "model_id":clip_snapshot_text(&c.model_id, super::tiers::MAX_MODEL_ID_BYTES, secrets),
                "harness":clip_snapshot_text(&c.harness, super::tiers::MAX_HARNESS_BYTES, secrets),
                "ended_at":c.ended_at,
                "reported_total_tokens":c.reported_total_tokens,
            });
            if !public {
                row["member_key"] = json!(c.member_key);
            }
            row
        })
        .collect();
    let runs = raw.totals.verification_runs;
    let passed = raw.totals.verification_runs_passed;
    let rate = if runs == 0 {
        0.0
    } else {
        decimal_round(100.0 * passed as f64 / runs as f64, 1)
    };
    let recent: Vec<_> = raw.recent_verifications.iter().map(|r| {
        let mut row = json!({"run_id":r.run_id,"task_id":r.task_id,"node_id":r.node_id,"tier":r.tier,"backend":r.backend,"ok":r.ok,"duration_ms":r.duration_ms,"peak_rss_mb":r.peak_rss_mb});
        if !public {
            row["lean_error_digest"] = json!(r.lean_error_digest);
            row["verifiable_fact"] = json!(r.verifiable_fact);
        }
        row
    }).collect();
    let mut policy = schedule(&raw.schedule);
    if public && policy.get("body").is_some() {
        policy["body"] = Value::Null;
    }
    let mut alerts = vec![];
    let pending = outcomes["pending_replan_proposals"].as_i64().unwrap_or(0);
    if pending > 0 {
        alerts.push(json!({"severity":"warn","code":"PENDING_REPLAN_PROPOSALS","message":format!("{pending} 项重拆提案待审批")}));
    }
    let replan = outcomes["needs_replan_nodes"].as_i64().unwrap_or(0);
    if replan > 0 {
        let mut alert = json!({"severity":"warn","code":"NEEDS_REPLAN","message":format!("请 Planner 复查 {replan} 个 NEEDS_REPLAN 节点")});
        if !public {
            let replan_tasks: Vec<&str> = raw
                .tasks
                .iter()
                .filter(|t| t.needs_replan_nodes > 0)
                .map(|t| t.task_id.as_str())
                .collect();
            alert["task_ids"] = json!(replan_tasks);
        }
        alerts.push(alert);
    }
    let expiring: Vec<_> = raw
        .active_leases
        .iter()
        .filter(|l| l.lease_expires_at <= now + 180.0)
        .map(|l| l.node_id.as_str())
        .collect();
    if !expiring.is_empty() {
        // Same as WORKER_OUTDATED: internal node ids stay private (#482).
        alerts.push(
            json!({"severity":"info","code":"EXPIRING_LEASES","message":if public {
                format!("请及时续租或交接：{} 个租约", expiring.len())
            } else {
                format!("请及时续租或交接：{}", expiring.join("、"))
            }}),
        );
    }
    let runtime = json!({
        "version":runtime.version,"server_time":now,"host_started_at":started,
        "uptime_seconds":(now-started).max(0.0) as u64,
        "total_active_minutes":decimal_round(raw.totals.active_seconds_total/60.0, 2),
        "total_compile_seconds":raw.totals.verification_ms_total/1000.0,
        "verify_runs_total":runs,"verify_runs_passed":passed,"verify_pass_rate_pct":rate,
    });
    let verifier_count = verifier_pool.map_or(0, |p| p.online_workers);
    let online = json!({
        "window_seconds":seconds,"total_nodes":planner_count+prover_count+researchers.len()+verifier_count,
        "role_counts":{"planner":planner_count,"prover":prover_count,"verifier":verifier_count,"researcher":researchers.len()},
        "planners":{"count":planners.len(),"members":planners},
        "provers": provers_value,
        "verifiers":verifiers,
    });
    let mut payload = json!({
        "model_tiers_summary":tier_snapshot.summary,"maintenance":raw.maintenance.enabled,"schedule":policy,
        "runtime":runtime, "online":online, "outcomes":outcomes, "alerts":alerts,
        "tokens":report.tokens,
        "recent_activity":{
            "recent_verifications":recent,"recent_completions":completions,
            "recent_notes":if public {json!([])} else {json!(raw.recent_notes)},"recent_notes_count":raw.usage.notes_count,
        },
    });
    if tasks_summary {
        payload["tasks_summary"] = Value::Array(tasks);
    }
    if leaderboards {
        let mut leaderboards = report.leaderboards;
        leaderboards["verifiers"] = if public {
            json!([])
        } else {
            json!(verifier_pool.map(|p| p.workers.clone()).unwrap_or_default())
        };
        payload["leaderboards"] = leaderboards;
    }
    Ok(payload)
}

#[cfg(test)]
mod tests;
