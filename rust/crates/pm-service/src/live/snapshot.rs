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
}

#[cfg(test)]
pub(super) fn project<R, S: SystemRepository>(
    svc: &LiveService<R, S>,
    raw: ClusterLiveRaw,
    tasks: Vec<Value>,
    window: Window,
    verifier_pool: Option<&verifiers::ExternalVerifierPoolSnapshot>,
) -> Result<Value, DomainError> {
    let ctx = ProjectContext {
        tier_snapshot: svc.tier_snapshot(),
        runtime: svc.runtime()?,
        secrets: Arc::clone(&svc.secrets),
        presence: Arc::clone(&svc.presence),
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
        &tier_snapshot.config.tier_overrides,
        boards,
    )?;
    let verifiers = super::verifiers::live_verifiers_summary(
        &runtime.verifier_mode,
        &runtime.backend,
        !public,
        verifier_pool,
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

/// Hash the Python JSON representation (sorted keys, UTF-8, comma/colon spaces).
pub fn snapshot_etag(snapshot: &Value, public: bool) -> String {
    let mut state = snapshot.clone();
    if let Some(runtime) = state.get_mut("runtime").and_then(Value::as_object_mut) {
        runtime.remove("server_time");
        runtime.remove("uptime_seconds");
        runtime.remove("host_started_at");
    }
    for role in ["planners", "provers"] {
        if let Some(members) = state
            .pointer_mut(&format!("/online/{role}/members"))
            .and_then(Value::as_array_mut)
        {
            for member in members.iter_mut().filter_map(Value::as_object_mut) {
                member.remove("last_seen_at");
                member.remove("last_action");
            }
        }
    }
    let strip_volatile_worker_fields = |workers: &mut Vec<Value>| {
        for w in workers.iter_mut().filter_map(Value::as_object_mut) {
            for volatile in [
                "last_heartbeat_at",
                "last_seen",
                "capacity_expires_at",
                "hardware_at",
                "last_selfcheck",
                "selfcheck_due_at",
                "cooldown_until",
            ] {
                w.remove(volatile);
            }
        }
    };
    if let Some(pool) = state.pointer_mut("/online/verifiers") {
        if let Some(workers) = pool.get_mut("workers").and_then(Value::as_array_mut) {
            strip_volatile_worker_fields(workers);
        }
        if let Some(queued) = pool.get_mut("queued") {
            *queued = json!({"count":queued["count"]});
        }
    }
    if let Some(workers) = state
        .pointer_mut("/leaderboards/verifiers")
        .and_then(Value::as_array_mut)
    {
        strip_volatile_worker_fields(workers);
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
        Value::Number(n) if n.as_str().contains(['.', 'e', 'E']) => {
            if let Some(f) = n.as_f64() {
                let repr = format!("{f:?}");
                if let Some((m, e)) = repr.split_once('e') {
                    out.push_str(&format!("{m}e{:+03}", e.parse::<i32>().unwrap()));
                } else {
                    out.push_str(&repr);
                }
            } else {
                out.push_str(n.as_str());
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

    #[test]
    fn etags_ignore_worker_last_seen_and_heartbeat_timestamps() {
        let mut verifiers_a = json!({
            "workers": [{
                "worker_id": "w-1",
                "status": "ONLINE",
                "last_heartbeat_at": 100.0,
                "last_seen": 100.0,
            }],
            "queued": {"count": 0, "max_wait_ms": 10},
        });
        let mut verifiers_b = verifiers_a.clone();
        verifiers_b["workers"][0]["last_heartbeat_at"] = json!(250.0);
        verifiers_b["workers"][0]["last_seen"] = json!(250.0);
        assert_eq!(
            super::super::verifiers_etag(&verifiers_a),
            super::super::verifiers_etag(&verifiers_b),
        );

        let snap_a = json!({
            "runtime": {"server_time": 100.0, "uptime_seconds": 10.0},
            "online": {"verifiers": {"queued": {"count": 0, "max_wait_ms": 5}}},
            "leaderboards": {
                "verifiers": [{
                    "worker_id": "w-1",
                    "status": "ONLINE",
                    "last_heartbeat_at": 100.0,
                    "last_seen": 100.0,
                }]
            }
        });
        let mut snap_b = snap_a.clone();
        snap_b["runtime"]["server_time"] = json!(250.0);
        snap_b["leaderboards"]["verifiers"][0]["last_heartbeat_at"] = json!(250.0);
        snap_b["leaderboards"]["verifiers"][0]["last_seen"] = json!(250.0);
        assert_eq!(snapshot_etag(&snap_a, false), snapshot_etag(&snap_b, false));
        // Mutating an actual worker field must still change the ETag.
        verifiers_a["workers"][0]["status"] = json!("OFFLINE");
        assert_ne!(
            super::super::verifiers_etag(&verifiers_a),
            super::super::verifiers_etag(&verifiers_b),
        );
    }

    #[test]
    fn python_json_and_etag_preserve_exact_wide_integers() {
        let a = (1u128 << 64) + 7;
        let b = (1u128 << 64) + 8;
        let mut encoded_a = String::new();
        python_json(
            &json!({"tokens": a, "float": 100.0, "sci": 1e-5, "big_sci": 1e20, "neg": -42}),
            &mut encoded_a,
        );
        assert_eq!(
            encoded_a,
            r#"{"big_sci": 1e+20, "float": 100.0, "neg": -42, "sci": 1e-05, "tokens": 18446744073709551623}"#,
        );
        let snap_a = json!({"tokens": {"self_reported_total": a}});
        let snap_b = json!({"tokens": {"self_reported_total": b}});
        assert_ne!(snapshot_etag(&snap_a, false), snapshot_etag(&snap_b, false));
    }

    #[test]
    fn admin_presence_is_counted_and_researchers_are_canonicalized() {
        use pm_domain::{
            ActiveLeaseRecord, ContributionEvent, ContributionNode, MemberPresenceRecord,
        };

        let info = RuntimeInfo {
            service: pm_domain::SERVICE_NAME.to_string(),
            version: pm_domain::HOST_VERSION.to_string(),
            api_mode: "headless".to_string(),
            database_backend: "postgresql".to_string(),
            backend: "lean".to_string(),
            verifier_mode: "remote".to_string(),
            public_dashboard: true,
            auth_required: true,
            github_login: false,
            endpoints: pm_domain::RuntimeEndpoints::default(),
        };
        let svc = LiveService::new(
            (),
            pm_data::MockSystemRepository::new(info),
            &crate::auth::StaticTokenConfig::default(),
            crate::live::tiers::TierConfig::default(),
        );
        let now = 1_000.0;
        let mut raw = ClusterLiveRaw {
            presence: vec![
                MemberPresenceRecord {
                    member_key: "OpsAdmin".into(),
                    role: "admin".into(),
                    roles: vec!["admin".into()],
                    harness: "cli".into(),
                    model_id: "m".into(),
                    last_seen_at: now - 5.0,
                    last_action: "manage_task".into(),
                },
                MemberPresenceRecord {
                    member_key: "Ada".into(),
                    role: "prover".into(),
                    roles: vec!["prover".into()],
                    harness: "cli".into(),
                    model_id: "m".into(),
                    last_seen_at: now - 5.0,
                    last_action: "claim_node".into(),
                },
            ],
            active_leases: vec![ActiveLeaseRecord {
                node_id: "n1".into(),
                task_id: "t1".into(),
                claimed_by: Some("Ada:prover-1".into()),
                model_id: "m".into(),
                model_family: Some("f".into()),
                harness: Some("cli".into()),
                lease_expires_at: now + 600.0,
                lease_epoch: 1,
                member_key: Some("Ada".into()),
                last_seen_at: Some(now - 5.0),
                last_action: "claim_node".into(),
            }],
            researchers: vec![
                "Ada:research-1".into(),
                " Ada ".into(),
                "Carl:slot-2".into(),
                "   ".into(),
            ],
            ..Default::default()
        };
        raw.contributions.nodes.push(ContributionNode {
            node_id: "n-admin".into(),
            contributor: Some("OpsAdmin".into()),
            difficulty: "normal".into(),
            status: "VERIFIED".into(),
            ..Default::default()
        });
        raw.contributions.events.push(ContributionEvent {
            operator: "Carl:slot-2".into(),
            kind: "claimed".into(),
            tokens_used: 10,
            ..Default::default()
        });

        let window = Window {
            now,
            started: 0.0,
            seconds: 300.0,
            public: false,
            tasks_summary: false,
            leaderboards: true,
            viewer_member: Some("OpsAdmin".into()),
            admin: true,
        };
        let (_, prover_keys) = super::super::presence::provers_with_tiers(
            &svc,
            &raw,
            &window,
            &svc.tier_snapshot().config,
        );
        let union = super::super::presence::online_member_union(&raw, &prover_keys);
        let legacy = super::super::presence::legacy_online_members(&raw);
        let expected: BTreeSet<String> = ["Ada", "Carl", "OpsAdmin"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(union, expected);
        assert_eq!(legacy, expected);

        raw.tasks = ["ACTIVE", "MERGED", "ACTIVE"]
            .map(|status| pm_domain::TaskSummaryRecord {
                status: status.into(),
                ..Default::default()
            })
            .to_vec();
        let snap = project(&svc, raw, vec![], window, None).unwrap();
        assert_eq!(
            snap["outcomes"]["task_status_counts"],
            json!({"ACTIVE":2,"MERGED":1})
        );
        assert!(snap.get("tasks_summary").is_none());
        assert_eq!(snap["online"]["planners"]["count"], 1);
        assert_eq!(
            snap["online"]["planners"]["members"][0]["member"],
            "OpsAdmin"
        );
        assert_eq!(snap["online"]["provers"]["count"], 1);
        assert_eq!(snap["online"]["provers"]["members"][0]["member"], "Ada");
        // Ada is counted once (in researcher bucket, not double-counted in prover).
        assert_eq!(snap["online"]["role_counts"]["planner"], 1);
        assert_eq!(snap["online"]["role_counts"]["prover"], 0);
        assert_eq!(snap["online"]["role_counts"]["researcher"], 2);
        assert_eq!(snap["online"]["total_nodes"], 3);

        let board = snap["leaderboards"]["members"].as_array().unwrap();
        let is_online = |name: &str| {
            board
                .iter()
                .find(|r| r["member"] == name)
                .unwrap_or_else(|| panic!("missing leaderboard row for {name}"))["online"]
                .as_bool()
                .unwrap()
        };
        assert!(is_online("OpsAdmin"));
        assert!(is_online("Carl"));
    }

    #[test]
    fn snapshot_etag_ignores_volatile_verifier_and_presence_fields() {
        let a = json!({
            "runtime": {"version": "4.2.0", "host_started_at": 1000.0},
            "online": {
                "provers": {
                    "count": 1,
                    "members": [{"member": "Ada", "last_action": "claim_node"}]
                }
            },
            "leaderboards": {
                "verifiers": [{
                    "worker_id": "w1",
                    "status": "ONLINE",
                    "last_heartbeat_at": 1001.0,
                    "capacity_expires_at": 1091.0,
                    "hardware_at": 1000.0,
                    "last_selfcheck": 950.0,
                    "selfcheck_due_at": 1550.0,
                    "cooldown_until": 0.0,
                }]
            }
        });
        let b = json!({
            "runtime": {"version": "4.2.0", "host_started_at": 2000.0},
            "online": {
                "provers": {
                    "count": 1,
                    "members": [{"member": "Ada", "last_action": "heartbeat"}]
                }
            },
            "leaderboards": {
                "verifiers": [{
                    "worker_id": "w1",
                    "status": "ONLINE",
                    "last_heartbeat_at": 1030.0,
                    "capacity_expires_at": 1120.0,
                    "hardware_at": 1020.0,
                    "last_selfcheck": 1010.0,
                    "selfcheck_due_at": 1610.0,
                    "cooldown_until": 5.0,
                }]
            }
        });
        assert_eq!(snapshot_etag(&a, false), snapshot_etag(&b, false));
        assert_eq!(snapshot_etag(&a, true), snapshot_etag(&b, true));
    }

    #[test]
    fn public_live_hides_queue_metrics_by_member_and_worker_while_private_keeps_them() {
        use crate::live::verifiers::ExternalVerifierPoolSnapshot;
        use pm_data::MockSystemRepository;
        use pm_domain::{RuntimeEndpoints, HOST_VERSION, SERVICE_NAME};

        let info = RuntimeInfo {
            service: SERVICE_NAME.to_string(),
            version: HOST_VERSION.to_string(),
            api_mode: "headless".to_string(),
            database_backend: "postgresql".to_string(),
            backend: "lean".to_string(),
            verifier_mode: "remote".to_string(),
            public_dashboard: true,
            auth_required: true,
            github_login: false,
            endpoints: RuntimeEndpoints::default(),
        };
        let svc = LiveService::new(
            (),
            MockSystemRepository::new(info),
            &StaticTokenConfig::default(),
            TierConfig::default(),
        );
        let pool = ExternalVerifierPoolSnapshot {
            online_workers: 1,
            total_workers: 1,
            attempt_classes: BTreeMap::from([("DONE".into(), 7), ("ENV_FAULT".into(), 2)]),
            queue_metrics_by_worker: BTreeMap::from([(
                "secret-worker-xyz".into(),
                BTreeMap::from([("DONE".into(), 7)]),
            )]),
            queue_metrics_by_member: BTreeMap::from([(
                "secret-member-abc".into(),
                BTreeMap::from([("DONE".into(), 7)]),
            )]),
            ..Default::default()
        };

        let public_snap = project(
            &svc,
            ClusterLiveRaw::default(),
            vec![],
            Window {
                now: 1000.0,
                started: 0.0,
                seconds: 300.0,
                public: true,
                tasks_summary: false,
                leaderboards: false,
                viewer_member: None,
                admin: false,
            },
            Some(&pool),
        )
        .unwrap();
        let pub_qm = &public_snap["online"]["verifiers"]["queue_metrics"];
        assert_eq!(pub_qm["by_class"]["DONE"], 7);
        assert_eq!(pub_qm["by_worker"], json!({}));
        assert_eq!(pub_qm["by_member"], json!({}));
        let pub_text = public_snap.to_string();
        assert!(!pub_text.contains("secret-worker-xyz"));
        assert!(!pub_text.contains("secret-member-abc"));

        let private_snap = project(
            &svc,
            ClusterLiveRaw::default(),
            vec![],
            Window {
                now: 1000.0,
                started: 0.0,
                seconds: 300.0,
                public: false,
                tasks_summary: false,
                leaderboards: false,
                viewer_member: Some("Ada".into()),
                admin: false,
            },
            Some(&pool),
        )
        .unwrap();
        let priv_qm = &private_snap["online"]["verifiers"]["queue_metrics"];
        assert_eq!(priv_qm["by_class"]["DONE"], 7);
        assert_eq!(priv_qm["by_worker"]["secret-worker-xyz"]["DONE"], 7);
        assert_eq!(priv_qm["by_member"]["secret-member-abc"]["DONE"], 7);
    }
}
