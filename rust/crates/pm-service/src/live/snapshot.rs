use super::*;
use pm_domain::ClusterLiveRaw;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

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
fn clip_snapshot_text(raw: &str, max_bytes: usize, secrets: &[String]) -> String {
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

pub(super) fn project<R, S: SystemRepository>(
    svc: &LiveService<R, S>,
    raw: ClusterLiveRaw,
    tasks: Vec<Value>,
    window: Window,
) -> Result<Value, DomainError> {
    let Window {
        now,
        started,
        seconds,
        public,
        tasks_summary,
        leaderboards,
        viewer_member,
        admin,
    } = window;
    let runtime = svc.runtime()?;
    let mut planners = vec![];
    let mut planner_ids = BTreeSet::new();
    let mut provers = BTreeMap::new();
    for p in &raw.presence {
        if p.roles.iter().any(|r| r == "planner") {
            planner_ids.insert(p.member_key.clone());
            planners.push(json!({"member":p.member_key,"roles":p.roles,"last_seen_at":p.last_seen_at,"last_action":clip_snapshot_text(&p.last_action, SNAPSHOT_LAST_ACTION_BYTES, svc.secrets.as_ref())}));
        }
        if p.roles.iter().any(|r| r == "prover") {
            provers.insert(p.member_key.clone(),json!({"member":p.member_key,"last_seen_at":p.last_seen_at,"last_action":clip_snapshot_text(&p.last_action, SNAPSHOT_LAST_ACTION_BYTES, svc.secrets.as_ref()),"harness":clip_snapshot_text(&p.harness, super::tiers::MAX_HARNESS_BYTES, svc.secrets.as_ref()),"model_id":clip_snapshot_text(&p.model_id, super::tiers::MAX_MODEL_ID_BYTES, svc.secrets.as_ref()),"leased_nodes":0}));
        }
    }
    for lease in &raw.active_leases {
        if let Some(owner) = lease.claimed_by.as_deref().or(lease.member_key.as_deref()) {
            let member = owner.split(':').next().unwrap_or(owner).trim();
            let p=provers.entry(member.into()).or_insert_with(||json!({"member":member,"last_seen_at":lease.last_seen_at,"last_action":clip_snapshot_text(&lease.last_action, SNAPSHOT_LAST_ACTION_BYTES, svc.secrets.as_ref()),"model_id":clip_snapshot_text(&lease.model_id, super::tiers::MAX_MODEL_ID_BYTES, svc.secrets.as_ref()),"harness":clip_snapshot_text(lease.harness.as_deref().unwrap_or("unknown"), super::tiers::MAX_HARNESS_BYTES, svc.secrets.as_ref()),"leased_nodes":0}));
            p["leased_nodes"] = json!(p["leased_nodes"].as_i64().unwrap_or(0) + 1);
        }
    }
    for (member, p) in &mut provers {
        // Public snapshots are shared. A member exception is visible only
        // to its owner and administrators on the private dashboard.
        let personal = !public && (admin || viewer_member.as_ref() == Some(member));
        p["model_tier"] = json!(svc.tiers.tier_for(
            p["model_id"].as_str().unwrap_or("unknown"),
            personal.then_some(member.as_str()),
        ));
    }
    let researchers: BTreeSet<_> = raw.researchers.iter().cloned().collect();
    let planner_count = planner_ids.difference(&researchers).count();
    let prover_count = provers
        .keys()
        .filter(|m| !planner_ids.contains(*m) && !researchers.contains(*m))
        .count();
    let online_members = planner_ids
        .iter()
        .chain(provers.keys())
        .chain(researchers.iter())
        .cloned()
        .collect();
    let report = super::contribution::aggregate(
        &raw.contributions,
        &online_members,
        &svc.tiers.tier_overrides,
        leaderboards,
    )?;
    let (mode, backend, stale) = raw.capacity.settings(
        &runtime.verifier_mode,
        &runtime.backend,
        svc.worker_stale_seconds,
    );
    let mut lanes = super::capacity::Capacity::new(&raw.capacity);
    let mut workers = vec![];
    let (mut online, mut busy, mut slots) = (0, 0i64, 0i64);
    for w in &raw.verifiers {
        let active = now - w.last_heartbeat_at <= stale;
        if active {
            online += 1;
            busy += i64::from(w.active_jobs);
            slots += i64::from(w.max_concurrency);
        }
        let caps: Value = if w.capabilities_json.is_empty() {
            json!({})
        } else {
            serde_json::from_str(&w.capabilities_json)
                .map_err(|_| DomainError::Internal("invalid worker capabilities".into()))?
        };
        let attempts: i64 = [
            w.jobs_completed,
            w.jobs_failed,
            w.jobs_failed_env,
            w.jobs_failed_resource,
            w.jobs_failed_transport,
        ]
        .into_iter()
        .map(i64::from)
        .sum();
        let average = if attempts == 0 {
            0.0
        } else {
            decimal_round(w.total_compile_ms as f64 / attempts as f64, 1)
        };
        let mut row = json!({
            "worker_id":w.worker_id, "member_id":w.member_id, "trusted":w.trusted, "backend":w.backend,
            "status":if active { "ONLINE" } else { "STALE" }, "worker_version":w.worker_version,
            "active_jobs":w.active_jobs, "max_concurrency":w.max_concurrency,
            "jobs_completed":w.jobs_completed, "jobs_failed":w.jobs_failed,
            "jobs_failed_env":w.jobs_failed_env, "jobs_failed_resource":w.jobs_failed_resource, "jobs_failed_transport":w.jobs_failed_transport,
            "avg_compile_ms":average, "total_compile_seconds":w.total_compile_ms as f64 / 1000.0,
            "update_available":caps["protocol_version"].is_null() && older_version(&w.worker_version,&runtime.version),
            "participant_shared_drafts":caps["participant_shared_drafts"] == true,
            "only_own":(!w.trusted && caps["participant_shared_drafts"] != true) || caps["only_own"] == true,
        });
        let owner = w.member_id.is_some() && w.member_id == viewer_member;
        if !public && (admin || owner) {
            row["hardware"] = w.hardware.clone().unwrap_or(Value::Null);
            row["hardware_at"] = json!(w.hardware_at);
        }
        let health = lanes.worker(w, &caps, backend, now, active, !public)?;
        if !public {
            row.as_object_mut().unwrap().extend(health);
            let counts = w.inventory_counts(&caps);
            row["module_count"] = json!(counts.modules);
            row["l2_module_count"] = json!(counts.l2_modules);
            let overlays = caps["cached_overlays"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            row["cached_overlay_count"] = json!(counts.overlays);
            row["cached_overlays"] = json!(overlays.iter().take(8).collect::<Vec<_>>());
        }
        workers.push(row);
    }
    workers.sort_by_key(|w| {
        (
            w["status"] != "ONLINE",
            std::cmp::Reverse(w["jobs_completed"].as_i64()),
            w["worker_id"].as_str().unwrap_or("").to_owned(),
        )
    });
    let jobs: BTreeMap<_, _> = [
        "QUEUED",
        "CLAIMED",
        "DONE",
        "FAILED",
        "FAILED_ENV",
        "FAILED_RESOURCE",
        "FAILED_TRANSPORT",
        "EXPIRED",
    ]
    .into_iter()
    .map(|status| {
        (
            status,
            raw.usage.job_counts.get(status).copied().unwrap_or(0),
        )
    })
    .collect();
    let wait_ms = raw
        .usage
        .oldest_queued_at
        .map(|t| decimal_round((now - t) * 1000.0, 1));
    let (capacity, capacity_alerts) = lanes.finish();
    // Dimension keys are worker- or member-supplied identities. Suppress any
    // credential-bearing key before serializing them as JSON property names.
    let mut telemetry = raw.telemetry;
    let groups = &mut telemetry.groups;
    for dimension in [
        &mut groups.by_class,
        &mut groups.by_worker,
        &mut groups.by_member,
    ] {
        dimension.retain(|key, _| scrub(key, &svc.secrets) == *key);
    }
    // Public board contract (#482): verifier worker identities stay private.
    // by_worker keys are raw worker_ids from verification_attempts, so the
    // public projection drops the dimension entirely; by_class is public and
    // by_member attribution is shown on the public leaderboard.
    if public {
        groups.by_worker.clear();
    }
    telemetry
        .attempt_classes
        .retain(|key, _| scrub(key, &svc.secrets) == *key);
    let mut verifiers = json!({
        "online_workers":online,"total_workers":workers.len(),"busy_slots":busy,"total_slots":slots,
        "verifier_mode":mode,"backend":backend,
        "jobs":jobs,"capacity":capacity,"capacity_alerts":capacity_alerts,"attempt_classes":telemetry.attempt_classes,
        "module_builds":raw.capacity.module_builds,"quorum_conflicts":raw.capacity.quorum_conflicts,"queue_metrics":telemetry.groups,
        "queued":{"count":jobs["QUEUED"],"max_wait_ms":wait_ms},
        "queue_wait_ms":{"p50":telemetry.wait.p50,"p95":telemetry.wait.p95,"max":telemetry.wait.max},
        "worker_attempt_ms":{"samples":telemetry.duration.samples,"p50":telemetry.duration.p50,"p95":telemetry.duration.p95},
    });
    if !public {
        verifiers["build_details"] = json!(raw.capacity.build_details);
    }
    let outcomes = json!({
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
                "model_id":clip_snapshot_text(&c.model_id, super::tiers::MAX_MODEL_ID_BYTES, svc.secrets.as_ref()),
                "harness":clip_snapshot_text(&c.harness, super::tiers::MAX_HARNESS_BYTES, svc.secrets.as_ref()),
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
    let conflicts = raw.capacity.quorum_conflicts;
    if conflicts > 0 {
        alerts.push(json!({"severity":"bad","code":"VERIFIER_QUORUM_CONFLICT","message":format!("{conflicts} 个正式检查的副本结果不一致，请复核")}));
    }
    if ["QUEUED", "CLAIMED"]
        .iter()
        .any(|s| raw.capacity.module_builds.get(*s).copied().unwrap_or(0) > 0)
    {
        alerts.push(json!({"severity":"info","code":"MODULE_BUILD_PENDING","message":"验证作业正在等待依赖模块构建"}));
    }
    let outdated: Vec<_> = workers
        .iter()
        .filter(|w| w["status"] == "ONLINE" && w["update_available"] == true)
        .filter_map(|w| w["worker_id"].as_str())
        .collect();
    if !outdated.is_empty() {
        // Public snapshots must not carry member host keys (#482): the
        // upgrade prompt is an operator action list, so aggregate it.
        alerts.push(
            json!({"severity":"info","code":"WORKER_OUTDATED","message":if public {
                format!("验证节点可升级：{} 个节点", outdated.len())
            } else {
                format!("验证节点可升级：{}", outdated.join("、"))
            }}),
        );
    }
    let pending = outcomes["pending_replan_proposals"].as_i64().unwrap_or(0);
    if pending > 0 {
        alerts.push(json!({"severity":"warn","code":"PENDING_REPLAN_PROPOSALS","message":format!("{pending} 项重拆提案待审批")}));
    }
    let replan = outcomes["needs_replan_nodes"].as_i64().unwrap_or(0);
    if replan > 0 {
        alerts.push(json!({"severity":"warn","code":"NEEDS_REPLAN","message":format!("请 Planner 复查 {replan} 个 NEEDS_REPLAN 节点")}));
    }
    for item in &capacity_alerts {
        let capability = item["capability"].as_str().unwrap_or_default();
        let queued = &item["queued"];
        alerts.push(json!({"severity":"warn","code":"VERIFIER_CAPACITY_EXHAUSTED","message":format!("{capability} 无可派槽位，{queued} 项等待中")}));
    }
    if mode == "remote" && online == 0 && jobs["QUEUED"] > 0 {
        alerts.push(json!({"severity":"bad","code":"VERIFIER_BACKLOG","message":format!("{} 个验证作业等待中，请启动 Verifier Worker", jobs["QUEUED"])}));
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
    let online = json!({
        "window_seconds":seconds,"total_nodes":planner_count+prover_count+researchers.len()+online,
        "role_counts":{"planner":planner_count,"prover":prover_count,"verifier":online,"researcher":researchers.len()},
        "planners":{"count":planners.len(),"members":planners},
        "provers":{
            "count":provers.len(),"members":provers.into_values().collect::<Vec<_>>(),
            "active_leased_nodes":raw.active_leases.len(),
        },
        "verifiers":verifiers,
    });
    let mut payload = json!({
        "model_tiers_summary":svc.tier_summary,"maintenance":raw.maintenance.enabled,"schedule":policy,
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
        if public {
            // 公开榜单契约（#482）：公开投影不暴露成员 worker 标识——移除原始
            // worker_id，保留成员归属、在线/可升级状态与统计；私有视图仍列操作标识。
            let redacted: Vec<Value> = workers
                .into_iter()
                .map(|mut row| {
                    if let Some(obj) = row.as_object_mut() {
                        obj.remove("worker_id");
                    }
                    row
                })
                .collect();
            leaderboards["verifiers"] = json!(redacted);
        } else {
            leaderboards["verifiers"] = json!(workers);
        }

        payload["leaderboards"] = leaderboards;
    }
    Ok(payload)
}

pub(super) fn older_version(worker: &str, host: &str) -> bool {
    fn parts(version: &str) -> Option<[u64; 3]> {
        let mut parts = version.strip_prefix('v').unwrap_or(version).split('.');
        let mut result = [0; 3];
        for item in &mut result {
            let n = parts.next()?;
            if !n.bytes().all(|c| c.is_ascii_digit()) || (n.len() > 1 && n.starts_with('0')) {
                return None;
            }
            *item = n.parse().ok()?;
        }
        parts.next().is_none().then_some(result)
    }
    parts(worker).zip(parts(host)).is_some_and(|(w, h)| w < h)
}

/// Hash the Python JSON representation (sorted keys, UTF-8, comma/colon spaces).
pub fn snapshot_etag(snapshot: &Value, public: bool) -> String {
    let mut state = snapshot.clone();
    if let Some(runtime) = state.get_mut("runtime").and_then(Value::as_object_mut) {
        runtime.remove("server_time");
        runtime.remove("uptime_seconds");
    }
    for role in ["planners", "provers"] {
        if let Some(members) = state
            .pointer_mut(&format!("/online/{role}/members"))
            .and_then(Value::as_array_mut)
        {
            for member in members.iter_mut().filter_map(Value::as_object_mut) {
                member.remove("last_seen_at");
                if role == "planners" {
                    member.remove("last_action");
                }
            }
        }
    }
    if let Some(pool) = state.pointer_mut("/online/verifiers") {
        if let Some(workers) = pool.get_mut("workers").and_then(Value::as_array_mut) {
            for w in workers.iter_mut().filter_map(Value::as_object_mut) {
                w.remove("last_heartbeat_at");
            }
        }
        if let Some(queued) = pool.get_mut("queued") {
            *queued = json!({"count":queued["count"]});
        }
    }
    let mut encoded = String::new();
    python_json(&json!([public, state]), &mut encoded);
    format!("W/\"{}\"", hex::encode(Sha256::digest(encoded.as_bytes())))
}
pub(super) fn python_json(v: &Value, out: &mut String) {
    match v {
        Value::Object(o) => {
            out.push('{');
            for (i, (k, value)) in o.iter().collect::<BTreeMap<_, _>>().into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ")
                }
                out.push_str(&json!(k).to_string());
                out.push_str(": ");
                python_json(value, out);
            }
            out.push('}');
        }
        Value::Array(a) => {
            out.push('[');
            for (i, value) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ")
                }
                python_json(value, out)
            }
            out.push(']');
        }
        Value::Number(n) if n.is_f64() => {
            let repr = format!("{:?}", n.as_f64().unwrap());
            if let Some((m, e)) = repr.split_once('e') {
                out.push_str(&format!("{m}e{:+03}", e.parse::<i32>().unwrap()));
            } else {
                out.push_str(&repr)
            }
        }
        _ => out.push_str(&v.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_snapshot_text_strips_nul_control_chars_on_char_boundaries() {
        let raw = format!("\u{0}{}\n", "é".repeat(80));
        let clipped = clip_snapshot_text(&raw, 64, &[]);
        assert_eq!(clipped, "é".repeat(32));
        assert_eq!(clipped.len(), 64);
    }
}
