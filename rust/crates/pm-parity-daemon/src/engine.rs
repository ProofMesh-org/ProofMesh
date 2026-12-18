//! Unattended campaign engine: barrier pre-flight, `pm-parity-lab` subtask
//! execution, atomic per-subtask checkpoints, resource circuit breakers and
//! sign-off-only promotion request packets.

use crate::fsio::{
    atomic_write, atomic_write_json, canonical_sha256, normalize_crlf, now_unix_ms, sha256_hex,
};
use crate::memory::memory_sample;
use crate::report::render_report;
use crate::spec::{CampaignSpec, SubtaskKind, SubtaskSpec, TargetSpec, TaskSpec};
use crate::state::{
    append_event, event, file_sha256, is_terminal_task_state, BarrierState, CheckpointPayload,
    StateLayout, StoredLimits, DAEMON_VERSION, RUN_CANDIDATE_BUDGET_EXHAUSTED, RUN_COMPLETED,
    RUN_MEMORY_WATERMARK_EXCEEDED, RUN_TIME_BUDGET_EXHAUSTED, STATUS_BARRIER_SKIPPED,
    STATUS_COMPLETED, STATUS_FAILED, STATUS_IN_PROGRESS,
};
use crate::DaemonError;
use pm_barrier_ledger::{
    check_route_barriers, default_failure_ledger, evaluate_promotion_candidate,
    parse_promotion_candidate, RouteBarrierQuery,
};
use pm_parity_lab::calibration::{validate_split_config, FrozenHoldout};
use pm_parity_lab::dual_rep::{evaluate_dual_representations, DualRepFixture};
use pm_parity_lab::harman_opt::Rational;
use pm_parity_lab::ineq_tracker::{search_best_inequality_chain, AnalyticRule, AnalyticTarget};
use pm_parity_lab::json::Json as LabJson;
use pm_parity_lab::probe_bridge::{default_candidates, run_bridged_experiment_with_candidates};
use pm_parity_lab::probes::{load_candidate_file, run_probe_with_source};
use pm_parity_lab::provenance::engine_source_sha256;
use pm_parity_lab::sieve::Deadline;
use pm_parity_lab::{DataSplit, LabError};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

/// Per-invocation resource guards.  `max_seconds` and `max_memory_mb` are
/// re-armed on every invocation (`resume-campaign` reloads them from the
/// checkpoint); the candidate budget is cumulative across resumes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOptions {
    pub max_seconds: u64,
    pub max_memory_mb: u64,
}

/// Public result of one daemon invocation.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RunOutcome {
    pub campaign_id: String,
    pub status: String,
    pub stop_reason: Option<String>,
    pub resumed: bool,
    pub state_dir: String,
    pub report_path: String,
    pub hashes_path: String,
    pub candidate_budget: u64,
    pub candidate_cost_spent: u64,
    pub tasks_total: usize,
    pub tasks_completed: u64,
    pub tasks_skipped_barrier: u64,
    pub tasks_failed: u64,
    pub subtasks_completed: u64,
    pub promotion_requests: u64,
    pub promoted: u64,
    pub peak_memory_mb: u64,
}

enum SubtaskOutcome {
    Ok { summary: Value, payload: Value },
    TimedOut(String),
    Failed(String),
}

/// Start a fresh campaign.  Refuses a non-empty state directory so an old
/// checkpoint can never be silently overwritten.
pub fn run_campaign(
    spec_path: &Path,
    state_dir: &Path,
    options: &RunOptions,
) -> Result<RunOutcome, DaemonError> {
    let layout = StateLayout::new(state_dir);
    crate::state::ensure_fresh_state_dir(state_dir).map_err(DaemonError::new)?;

    let raw = fs::read(spec_path).map_err(|error| {
        DaemonError::new(format!("read spec {} failed: {error}", spec_path.display()))
    })?;
    let normalized = normalize_crlf(&raw);
    let text = std::str::from_utf8(&normalized)
        .map_err(|error| DaemonError::new(format!("campaign spec is not UTF-8: {error}")))?;
    let spec = CampaignSpec::parse(text).map_err(DaemonError::new)?;
    let spec_sha256 = sha256_hex(&normalized);
    let limits = StoredLimits {
        max_seconds: options.max_seconds,
        max_memory_mb: options.max_memory_mb,
    };
    let now = now_unix_ms();
    let payload = CheckpointPayload::initial(&spec, &spec_sha256, &limits, now);

    atomic_write(&layout.spec(), &normalized)
        .map_err(|error| DaemonError::new(format!("write spec copy failed: {error}")))?;
    layout
        .persist_checkpoint(&payload)
        .map_err(DaemonError::new)?;

    let run_id = new_run_id(now);
    let mut runtime = Runtime::new(layout, spec, payload, limits, run_id, false);
    runtime.emit(
        "campaign_started",
        json!({
            "campaign_id": runtime.spec.campaign_id,
            "spec_sha256": runtime.spec_sha256(),
            "max_seconds": runtime.limits.max_seconds,
            "max_memory_mb": runtime.limits.max_memory_mb,
            "candidate_budget": runtime.payload.candidate_budget,
            "tasks_total": runtime.payload.tasks.len(),
        }),
    )?;
    runtime.persist()?;
    runtime.drive()
}

/// Resume the campaign stored in `state_dir`.  Completed subtasks are never
/// recomputed; a completed campaign is a verified no-op apart from refreshing
/// the report and hash manifest.
pub fn resume_campaign(state_dir: &Path) -> Result<RunOutcome, DaemonError> {
    let layout = StateLayout::new(state_dir);
    if !layout.checkpoint().exists() {
        return Err(DaemonError::new(format!(
            "no checkpoint found in {}; run run-campaign first",
            state_dir.display()
        )));
    }
    let mut payload = layout.load_checkpoint().map_err(DaemonError::new)?;
    let spec_bytes = fs::read(layout.spec()).map_err(|error| {
        DaemonError::new(format!(
            "read stored campaign spec {} failed: {error}",
            layout.spec().display()
        ))
    })?;
    let actual_spec_sha256 = sha256_hex(&spec_bytes);
    if actual_spec_sha256 != payload.spec_sha256 {
        return Err(DaemonError::new(format!(
            "campaign_spec.json digest mismatch: checkpoint expects {}, file is {}",
            payload.spec_sha256, actual_spec_sha256
        )));
    }
    let spec_text = std::str::from_utf8(&spec_bytes)
        .map_err(|error| DaemonError::new(format!("stored campaign spec is not UTF-8: {error}")))?;
    let spec = CampaignSpec::parse(spec_text).map_err(DaemonError::new)?;
    validate_resume_shape(&spec, &payload)?;

    let limits = payload.limits.clone();
    payload.run_count += 1;
    payload.status = STATUS_IN_PROGRESS.to_string();
    payload.stop_reason = None;
    let run_id = new_run_id(now_unix_ms());
    let mut runtime = Runtime::new(layout, spec, payload, limits, run_id, true);
    runtime.emit(
        "resume_started",
        json!({
            "campaign_id": runtime.spec.campaign_id,
            "run_count": runtime.payload.run_count,
            "candidate_cost_spent": runtime.payload.candidate_cost_spent,
            "subtasks_completed": runtime.payload.subtasks_completed,
        }),
    )?;
    runtime.persist()?;
    runtime.drive()
}

fn validate_resume_shape(
    spec: &CampaignSpec,
    payload: &CheckpointPayload,
) -> Result<(), DaemonError> {
    if spec.campaign_id != payload.campaign_id {
        return Err(DaemonError::new(format!(
            "stored spec campaign_id '{}' does not match checkpoint '{}'",
            spec.campaign_id, payload.campaign_id
        )));
    }
    if spec.candidate_budget != payload.candidate_budget {
        return Err(DaemonError::new(
            "stored spec candidate_budget does not match checkpoint",
        ));
    }
    if spec.tasks.len() != payload.tasks.len() {
        return Err(DaemonError::new(
            "stored spec task count does not match checkpoint",
        ));
    }
    for (task_spec, task_state) in spec.tasks.iter().zip(payload.tasks.iter()) {
        if task_spec.task_id != task_state.task_id {
            return Err(DaemonError::new(format!(
                "stored spec task order mismatch: expected '{}', found '{}'",
                task_state.task_id, task_spec.task_id
            )));
        }
        if task_spec.subtasks.len() != task_state.subtasks.len() {
            return Err(DaemonError::new(format!(
                "task '{}': stored spec subtask count does not match checkpoint",
                task_spec.task_id
            )));
        }
        for (subtask_spec, subtask_state) in
            task_spec.subtasks.iter().zip(task_state.subtasks.iter())
        {
            if subtask_spec.subtask_id != subtask_state.subtask_id
                || subtask_spec.kind_label() != subtask_state.kind
                || subtask_spec.candidate_cost() != subtask_state.candidate_cost
            {
                return Err(DaemonError::new(format!(
                    "task '{}': stored spec subtask '{}' does not match checkpoint",
                    task_spec.task_id, subtask_spec.subtask_id
                )));
            }
        }
    }
    Ok(())
}

fn new_run_id(now: u64) -> String {
    format!("run-{now}-{}", std::process::id())
}

struct Runtime {
    layout: StateLayout,
    spec: CampaignSpec,
    payload: CheckpointPayload,
    limits: StoredLimits,
    run_id: String,
    start: Instant,
    deadline: Option<Instant>,
    resumed: bool,
}

impl Runtime {
    fn new(
        layout: StateLayout,
        spec: CampaignSpec,
        payload: CheckpointPayload,
        limits: StoredLimits,
        run_id: String,
        resumed: bool,
    ) -> Self {
        let start = Instant::now();
        let deadline = start.checked_add(Duration::from_secs(limits.max_seconds));
        Self {
            layout,
            spec,
            payload,
            limits,
            run_id,
            start,
            deadline,
            resumed,
        }
    }

    fn spec_sha256(&self) -> String {
        self.payload.spec_sha256.clone()
    }

    fn task_state(&self, task_id: &str) -> &crate::state::TaskState {
        self.payload
            .tasks
            .iter()
            .find(|task| task.task_id == task_id)
            .expect("validated task id exists in checkpoint")
    }

    fn task_state_mut(&mut self, task_id: &str) -> &mut crate::state::TaskState {
        self.payload
            .tasks
            .iter_mut()
            .find(|task| task.task_id == task_id)
            .expect("validated task id exists in checkpoint")
    }

    fn refresh_peak_memory(&mut self) {
        let sample = memory_sample();
        if sample.peak_mb > self.payload.peak_memory_mb {
            self.payload.peak_memory_mb = sample.peak_mb;
        }
    }

    fn persist(&mut self) -> Result<String, DaemonError> {
        self.refresh_peak_memory();
        self.payload.refresh_counters();
        self.payload.updated_at_unix_ms = now_unix_ms();
        self.layout
            .persist_checkpoint(&self.payload)
            .map_err(DaemonError::new)
    }

    fn emit(&self, name: &str, fields: Value) -> Result<(), DaemonError> {
        append_event(&self.layout, event(&self.run_id, name, fields)).map_err(DaemonError::new)
    }

    fn time_exhausted(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// Check the per-invocation circuit breakers.  Returns the stop status
    /// when the campaign must halt gracefully before starting more work.
    fn resource_breaker(&mut self) -> Option<&'static str> {
        self.refresh_peak_memory();
        if self.time_exhausted() {
            return Some(RUN_TIME_BUDGET_EXHAUSTED);
        }
        let sample = memory_sample();
        if self.limits.max_memory_mb == 0 || sample.current_mb >= self.limits.max_memory_mb {
            return Some(RUN_MEMORY_WATERMARK_EXCEEDED);
        }
        None
    }

    fn allowed_subtask_time(&self, timeout_secs: u64) -> Option<Duration> {
        let guard = Duration::from_secs(timeout_secs);
        match self.deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    None
                } else {
                    Some(remaining.min(guard))
                }
            }
            None => Some(guard),
        }
    }

    /// Main durable loop.  Every state transition that spends compute is
    /// followed by a checkpoint write before the next subtask can start.
    fn drive(mut self) -> Result<RunOutcome, DaemonError> {
        let task_specs = self.spec.tasks.clone();
        for task_spec in &task_specs {
            let task_id = task_spec.task_id.clone();
            let state = self.task_state(&task_id).state.clone();
            if is_terminal_task_state(&state) {
                self.emit(
                    "task_resumed_skip_terminal",
                    json!({"task_id": task_id, "state": state, "recomputed": false}),
                )?;
                continue;
            }
            if let Some(reason) = self.resource_breaker() {
                return self.finish(reason);
            }
            {
                let task = self.task_state_mut(&task_id);
                task.state = STATUS_IN_PROGRESS.to_string();
                if task.started_at_unix_ms.is_none() {
                    task.started_at_unix_ms = Some(now_unix_ms());
                }
            }
            self.emit(
                "task_start",
                json!({"task_id": task_id, "title": task_spec.title, "family_id": task_spec.family_id}),
            )?;
            self.ensure_barrier_checked(&task_id, task_spec)?;
            let barrier_hit = self
                .task_state(&task_id)
                .barrier
                .as_ref()
                .is_some_and(|barrier| barrier.red_flag);
            if barrier_hit {
                let hit_ids = self
                    .task_state(&task_id)
                    .barrier
                    .as_ref()
                    .map(|barrier| barrier.hit_ids.clone())
                    .unwrap_or_default();
                {
                    let task = self.task_state_mut(&task_id);
                    task.state = STATUS_BARRIER_SKIPPED.to_string();
                    task.error = None;
                    task.completed_at_unix_ms = Some(now_unix_ms());
                }
                self.persist()?;
                self.emit(
                    "task_skipped_barrier",
                    json!({
                        "task_id": task_id,
                        "reason": "barrier_ledger_hit",
                        "circuit_breaker": true,
                        "ran_any_subtask": false,
                        "hit_ids": hit_ids,
                    }),
                )?;
                continue;
            }

            let mut task_failed = false;
            for subtask_spec in &task_spec.subtasks {
                let subtask_id = subtask_spec.subtask_id.clone();
                let already_completed = self
                    .task_state(&task_id)
                    .subtask(&subtask_id)
                    .is_some_and(|subtask| subtask.state == STATUS_COMPLETED);
                if already_completed {
                    self.emit(
                        "subtask_resumed_skip",
                        json!({
                            "task_id": task_id,
                            "subtask_id": subtask_id,
                            "reason": "already_checkpointed_completed",
                            "recomputed": false,
                        }),
                    )?;
                    continue;
                }
                if let Some(reason) = self.resource_breaker() {
                    return self.finish(reason);
                }
                let cost = subtask_spec.candidate_cost();
                let remaining = self
                    .payload
                    .candidate_budget
                    .saturating_sub(self.payload.candidate_cost_spent);
                if cost > remaining {
                    return self.finish(RUN_CANDIDATE_BUDGET_EXHAUSTED);
                }
                let Some(allowed) = self.allowed_subtask_time(subtask_spec.timeout_secs()) else {
                    return self.finish(RUN_TIME_BUDGET_EXHAUSTED);
                };
                self.emit(
                    "subtask_start",
                    json!({
                        "task_id": task_id,
                        "subtask_id": subtask_id,
                        "kind": subtask_spec.kind_label(),
                        "candidate_cost": cost,
                        "allowed_seconds": allowed.as_secs(),
                    }),
                )?;
                let started = Instant::now();
                let deadline = Deadline::from_duration(allowed);
                let outcome = execute_subtask(subtask_spec, &deadline);
                let elapsed_ms = started.elapsed().as_millis() as u64;
                match outcome {
                    SubtaskOutcome::Ok { summary, payload } => {
                        let result = json!({
                            "schema_version": 1,
                            "daemon_version": DAEMON_VERSION,
                            "campaign_id": self.spec.campaign_id,
                            "task_id": task_id,
                            "subtask_id": subtask_id,
                            "kind": subtask_spec.kind_label(),
                            "status": "ok",
                            "summary": summary,
                            "payload": payload,
                            "elapsed_ms": elapsed_ms,
                        });
                        let rel = StateLayout::result_rel(&task_id, &subtask_id);
                        let path = self.layout.resolve(&rel);
                        atomic_write_json(&path, &result).map_err(|error| {
                            DaemonError::new(format!("write result failed: {error}"))
                        })?;
                        let digest = file_sha256(&path).map_err(DaemonError::new)?;
                        {
                            let task = self.task_state_mut(&task_id);
                            let subtask = task.subtask_mut(&subtask_id).expect("subtask exists");
                            subtask.state = STATUS_COMPLETED.to_string();
                            subtask.result_rel_path = Some(rel.clone());
                            subtask.result_sha256 = Some(digest.clone());
                            subtask.summary = Some(summary);
                            subtask.elapsed_ms = elapsed_ms;
                            subtask.error = None;
                            subtask.completed_at_unix_ms = Some(now_unix_ms());
                        }
                        self.persist()?;
                        self.emit(
                            "subtask_completed",
                            json!({
                                "task_id": task_id,
                                "subtask_id": subtask_id,
                                "kind": subtask_spec.kind_label(),
                                "result_rel_path": rel,
                                "result_sha256": digest,
                                "elapsed_ms": elapsed_ms,
                                "candidate_cost": cost,
                            }),
                        )?;
                    }
                    SubtaskOutcome::TimedOut(message) => {
                        if self.time_exhausted() {
                            self.emit(
                                "subtask_timed_out",
                                json!({
                                    "task_id": task_id,
                                    "subtask_id": subtask_id,
                                    "reason": RUN_TIME_BUDGET_EXHAUSTED,
                                    "message": message,
                                }),
                            )?;
                            return self.finish(RUN_TIME_BUDGET_EXHAUSTED);
                        }
                        self.mark_subtask_failed(
                            &task_id,
                            &subtask_id,
                            &format!("subtask timeout: {message}"),
                            elapsed_ms,
                        )?;
                        task_failed = true;
                        break;
                    }
                    SubtaskOutcome::Failed(message) => {
                        self.mark_subtask_failed(&task_id, &subtask_id, &message, elapsed_ms)?;
                        task_failed = true;
                        break;
                    }
                }
            }
            if task_failed {
                continue;
            }
            let all_completed = self
                .task_state(&task_id)
                .subtasks
                .iter()
                .all(|subtask| subtask.state == STATUS_COMPLETED);
            if !all_completed {
                return Err(DaemonError::new(format!(
                    "task '{task_id}' has unfinished subtasks but no stop reason; refusing to finalize"
                )));
            }
            self.finalize_task(&task_id, task_spec)?;
        }
        self.finish(RUN_COMPLETED)
    }

    fn ensure_barrier_checked(
        &mut self,
        task_id: &str,
        task_spec: &TaskSpec,
    ) -> Result<(), DaemonError> {
        if self.task_state(task_id).barrier.is_some() {
            return Ok(());
        }
        let query = RouteBarrierQuery {
            query: task_spec.resolved_barrier_query(&self.spec.campaign_id),
            family_id: Some(task_spec.family_id.clone()),
            parity_class: Some(task_spec.parity_class.clone()),
            shift_regime: task_spec.shift_regime.clone(),
            missing_inputs: task_spec
                .missing_inputs
                .iter()
                .map(|missing| missing.text.clone())
                .collect(),
        };
        let report = check_route_barriers(&query, default_failure_ledger());
        let rel = StateLayout::barrier_rel(task_id);
        atomic_write_json(&self.layout.resolve(&rel), &report.to_json())
            .map_err(|error| DaemonError::new(format!("write barrier report failed: {error}")))?;
        let hit_ids: Vec<String> = report
            .barrier_hits
            .iter()
            .map(|hit| hit.id.clone())
            .collect();
        let hit_status_classes: Vec<String> = report
            .barrier_hits
            .iter()
            .map(|hit| hit.status_class.clone())
            .collect();
        let state = BarrierState {
            red_flag: report.red_flag,
            hit_ids: hit_ids.clone(),
            hit_status_classes: hit_status_classes.clone(),
            report_rel_path: rel.clone(),
            checked_at_unix_ms: now_unix_ms(),
            ledger_source: report.ledger_source.clone(),
            ledger_pinned_commit: report.ledger_pinned_commit.clone(),
            ledger_snapshot_sha256: report.ledger_snapshot_sha256.clone(),
        };
        self.task_state_mut(task_id).barrier = Some(state);
        let red_flag = report.red_flag;
        self.persist()?;
        self.emit(
            "barrier_check",
            json!({
                "task_id": task_id,
                "red_flag": red_flag,
                "hit_ids": hit_ids,
                "hit_status_classes": hit_status_classes,
                "report_rel_path": rel,
                "ledger_source": report.ledger_source,
                "ledger_pinned_commit": report.ledger_pinned_commit,
                "ledger_snapshot_sha256": report.ledger_snapshot_sha256,
            }),
        )?;
        Ok(())
    }

    fn mark_subtask_failed(
        &mut self,
        task_id: &str,
        subtask_id: &str,
        message: &str,
        elapsed_ms: u64,
    ) -> Result<(), DaemonError> {
        {
            let task = self.task_state_mut(task_id);
            let subtask = task.subtask_mut(subtask_id).expect("subtask exists");
            subtask.state = STATUS_FAILED.to_string();
            subtask.error = Some(message.to_string());
            subtask.elapsed_ms = elapsed_ms;
            subtask.completed_at_unix_ms = Some(now_unix_ms());
            task.state = STATUS_FAILED.to_string();
            task.error = Some(message.to_string());
            task.completed_at_unix_ms = Some(now_unix_ms());
        }
        self.persist()?;
        self.emit(
            "subtask_failed",
            json!({
                "task_id": task_id,
                "subtask_id": subtask_id,
                "error": message,
                "elapsed_ms": elapsed_ms,
                "task_state": STATUS_FAILED,
            }),
        )?;
        Ok(())
    }

    /// Emit the sign-off-only promotion request, task evidence and task report
    /// for a fully completed task, then checkpoint it.
    fn finalize_task(&mut self, task_id: &str, task_spec: &TaskSpec) -> Result<(), DaemonError> {
        let task_state = self.task_state(task_id).clone();
        let barrier = task_state
            .barrier
            .clone()
            .ok_or_else(|| DaemonError::new(format!("task '{task_id}' has no barrier record")))?;
        if barrier.red_flag {
            return Err(DaemonError::new(format!(
                "task '{task_id}' has a barrier hit and must not produce a promotion request"
            )));
        }
        let candidate_id = task_spec.resolved_candidate_id(&self.spec.campaign_id);

        let subtask_evidence: Vec<Value> = task_spec
            .subtasks
            .iter()
            .map(|subtask_spec| {
                let subtask = task_state
                    .subtask(&subtask_spec.subtask_id)
                    .expect("validated subtask exists");
                json!({
                    "subtask_id": subtask_spec.subtask_id,
                    "kind": subtask_spec.kind_label(),
                    "candidate_cost": subtask.candidate_cost,
                    "result_rel_path": subtask.result_rel_path,
                    "result_sha256": subtask.result_sha256,
                    "summary": subtask.summary,
                })
            })
            .collect();
        let task_cost: u64 = task_state
            .subtasks
            .iter()
            .map(|subtask| subtask.candidate_cost)
            .sum();
        let evidence = json!({
            "schema_version": 1,
            "daemon_version": DAEMON_VERSION,
            "campaign_id": self.spec.campaign_id,
            "task_id": task_id,
            "candidate_id": candidate_id,
            "family_id": task_spec.family_id,
            "parity_class": task_spec.parity_class,
            "shift_regime": task_spec.shift_regime,
            "representation_kind": task_spec.representation_kind,
            "target_problem": task_spec.target_problem,
            "title": task_spec.title,
            "barrier_check": {
                "red_flag": barrier.red_flag,
                "hit_ids": barrier.hit_ids,
                "hit_status_classes": barrier.hit_status_classes,
                "report_rel_path": barrier.report_rel_path,
                "ledger_source": barrier.ledger_source,
                "ledger_pinned_commit": barrier.ledger_pinned_commit,
                "ledger_snapshot_sha256": barrier.ledger_snapshot_sha256,
            },
            "subtasks": subtask_evidence,
            "candidate_cost_spent_for_task": task_cost,
        });
        let evidence_rel = StateLayout::evidence_rel(task_id);
        atomic_write_json(&self.layout.resolve(&evidence_rel), &evidence)
            .map_err(|error| DaemonError::new(format!("write evidence failed: {error}")))?;
        let source_sha256 = canonical_sha256(&evidence);

        let task_value = serde_json::to_value(task_spec)
            .map_err(|error| DaemonError::new(format!("serialize task spec failed: {error}")))?;
        let config_value = json!({
            "schema_version": 1,
            "kind": "pm-parity-daemon/task-config",
            "daemon_version": DAEMON_VERSION,
            "campaign_id": self.spec.campaign_id,
            "candidate_budget": self.spec.candidate_budget,
            "task": task_value,
        });
        let config_sha256 = canonical_sha256(&config_value);

        let missing_inputs: Vec<Value> = task_spec
            .missing_inputs
            .iter()
            .map(|missing| {
                json!({
                    "text": missing.text,
                    "tier": missing.tier,
                    "isolated": missing.isolated,
                })
            })
            .collect();
        let draft_report_sha256 = "0".repeat(64);
        let draft_packet = build_request_packet(
            task_spec,
            &candidate_id,
            &self.spec.campaign_id,
            &missing_inputs,
            &source_sha256,
            &config_sha256,
            &draft_report_sha256,
        );
        let draft_parsed = parse_promotion_candidate(&draft_packet.to_string())
            .map_err(|reasons| {
                DaemonError::new(format!(
                    "generated request packet for '{candidate_id}' is not accepted by the validate_parity_promotion parser: {reasons:?}"
                ))
            })?;
        let preview =
            evaluate_promotion_candidate(&draft_parsed, &BTreeSet::new(), default_failure_ledger());
        let gate_preview = preview.to_json();

        let mut summary = json!({
            "schema_version": 1,
            "daemon_version": DAEMON_VERSION,
            "campaign_id": self.spec.campaign_id,
            "task_id": task_id,
            "title": task_spec.title,
            "candidate_id": candidate_id,
            "family_id": task_spec.family_id,
            "parity_class": task_spec.parity_class,
            "shift_regime": task_spec.shift_regime,
            "representation_kind": task_spec.representation_kind,
            "target_problem": task_spec.target_problem,
            "status": STATUS_COMPLETED,
            "subtask_count": task_state.subtasks.len(),
            "candidate_cost_spent_for_task": task_cost,
            "config_sha256": config_sha256,
            "source_sha256": source_sha256,
            "evidence_rel_path": evidence_rel,
            "barrier_check": {
                "red_flag": false,
                "ledger_pinned_commit": barrier.ledger_pinned_commit,
                "ledger_snapshot_sha256": barrier.ledger_snapshot_sha256,
            },
            "subtasks": task_state.subtasks.iter().map(|subtask| json!({
                "subtask_id": subtask.subtask_id,
                "kind": subtask.kind,
                "candidate_cost": subtask.candidate_cost,
                "result_rel_path": subtask.result_rel_path,
                "result_sha256": subtask.result_sha256,
                "summary": subtask.summary,
            })).collect::<Vec<_>>(),
            "requires_reflector_signoff": true,
            "promoted": false,
            "gate_preview": gate_preview,
        });
        let report_sha256 = canonical_sha256(&summary);
        summary["report_sha256"] = json!(report_sha256);

        let packet = build_request_packet(
            task_spec,
            &candidate_id,
            &self.spec.campaign_id,
            &missing_inputs,
            &source_sha256,
            &config_sha256,
            &report_sha256,
        );
        let parsed = parse_promotion_candidate(&packet.to_string()).map_err(|reasons| {
            DaemonError::new(format!(
                "final request packet for '{candidate_id}' is not accepted by the validate_parity_promotion parser: {reasons:?}"
            ))
        })?;
        let final_preview =
            evaluate_promotion_candidate(&parsed, &BTreeSet::new(), default_failure_ledger());
        if final_preview.to_json() != gate_preview {
            return Err(DaemonError::new(
                "gate preview changed after the report digest was fixed; refusing to write the request",
            ));
        }
        if packet.get("requires_reflector_signoff") != Some(&Value::Bool(true))
            || packet.get("promoted") != Some(&Value::Bool(false))
        {
            return Err(DaemonError::new(
                "request packet violates the sign-off-only redline (requires_reflector_signoff=true, promoted=false)",
            ));
        }

        let request_rel = StateLayout::request_rel(&candidate_id);
        atomic_write_json(&self.layout.resolve(&request_rel), &packet)
            .map_err(|error| DaemonError::new(format!("write request packet failed: {error}")))?;
        let summary_rel = StateLayout::task_summary_rel(task_id);
        atomic_write_json(&self.layout.resolve(&summary_rel), &summary)
            .map_err(|error| DaemonError::new(format!("write task summary failed: {error}")))?;

        {
            let task = self.task_state_mut(task_id);
            task.state = STATUS_COMPLETED.to_string();
            task.request_rel_path = Some(request_rel.clone());
            task.task_summary_rel_path = Some(summary_rel.clone());
            task.config_sha256 = Some(config_sha256.clone());
            task.source_sha256 = Some(source_sha256.clone());
            task.report_sha256 = Some(report_sha256.clone());
            task.error = None;
            task.completed_at_unix_ms = Some(now_unix_ms());
        }
        self.persist()?;
        self.emit(
            "task_completed",
            json!({
                "task_id": task_id,
                "candidate_id": candidate_id,
                "request_rel_path": request_rel,
                "task_summary_rel_path": summary_rel,
                "config_sha256": config_sha256,
                "source_sha256": source_sha256,
                "report_sha256": report_sha256,
                "gate_preview_allowed": preview.allowed,
                "gate_preview_tier": preview.tier.as_str(),
            }),
        )?;
        self.emit(
            "promotion_request_written",
            json!({
                "task_id": task_id,
                "candidate_id": candidate_id,
                "request_rel_path": request_rel,
                "requires_reflector_signoff": true,
                "promoted": false,
                "auto_promoted": false,
                "gate_preview_allowed": preview.allowed,
                "gate_preview_tier": preview.tier.as_str(),
                "gate_preview_blocked_reasons": preview.blocked_reasons,
            }),
        )?;
        Ok(())
    }

    /// Stop (or complete) the campaign, atomically persist the end state, and
    /// refresh the report and hash manifest.
    fn finish(mut self, status: &str) -> Result<RunOutcome, DaemonError> {
        let completed = status == RUN_COMPLETED;
        self.payload.status = status.to_string();
        self.payload.stop_reason = if completed {
            None
        } else {
            Some(status.to_string())
        };
        self.refresh_peak_memory();
        self.payload.refresh_counters();
        if !completed {
            self.emit(
                "stop_triggered",
                json!({
                    "reason": status,
                    "candidate_cost_spent": self.payload.candidate_cost_spent,
                    "candidate_budget": self.payload.candidate_budget,
                    "peak_memory_mb": self.payload.peak_memory_mb,
                    "elapsed_ms": self.start.elapsed().as_millis() as u64,
                }),
            )?;
        }
        self.persist()?;
        finalize_run(
            &self.layout,
            &self.spec,
            &mut self.payload,
            self.resumed,
            &self.run_id,
        )
    }
}

fn build_request_packet(
    task_spec: &TaskSpec,
    candidate_id: &str,
    campaign_id: &str,
    missing_inputs: &[Value],
    source_sha256: &str,
    config_sha256: &str,
    report_sha256: &str,
) -> Value {
    let mut packet = serde_json::Map::new();
    packet.insert("candidate_id".to_string(), json!(candidate_id));
    packet.insert("family_id".to_string(), json!(task_spec.family_id));
    packet.insert("parity_class".to_string(), json!(task_spec.parity_class));
    if let Some(shift_regime) = &task_spec.shift_regime {
        if !shift_regime.trim().is_empty() {
            packet.insert("shift_regime".to_string(), json!(shift_regime));
        }
    }
    if let Some(representation_kind) = &task_spec.representation_kind {
        if !representation_kind.trim().is_empty() {
            packet.insert(
                "representation_kind".to_string(),
                json!(representation_kind),
            );
        }
    }
    packet.insert("source_sha256".to_string(), json!(source_sha256));
    packet.insert("config_sha256".to_string(), json!(config_sha256));
    packet.insert("report_sha256".to_string(), json!(report_sha256));
    if let Some(skeleton) = &task_spec.lean_reduction_skeleton {
        if !skeleton.trim().is_empty() {
            packet.insert(
                "lean_reduction_skeleton".to_string(),
                json!(skeleton.trim()),
            );
        }
    }
    if !task_spec.route_description.trim().is_empty() {
        packet.insert(
            "route_description".to_string(),
            json!(task_spec.route_description.trim()),
        );
    }
    packet.insert("missing_inputs".to_string(), json!(missing_inputs));
    packet.insert("requires_reflector_signoff".to_string(), json!(true));
    packet.insert("promoted".to_string(), json!(false));
    packet.insert(
        "promotion_status".to_string(),
        json!("requires_reflector_signoff"),
    );
    packet.insert("campaign_id".to_string(), json!(campaign_id));
    packet.insert("task_id".to_string(), json!(task_spec.task_id));
    packet.insert("daemon_version".to_string(), json!(DAEMON_VERSION));
    Value::Object(packet)
}

/// Refresh CAMPAIGN_REPORT.md and hashes.txt from the durable checkpoint.
fn finalize_run(
    layout: &StateLayout,
    spec: &CampaignSpec,
    payload: &mut CheckpointPayload,
    resumed: bool,
    run_id: &str,
) -> Result<RunOutcome, DaemonError> {
    payload.updated_at_unix_ms = now_unix_ms();
    payload.refresh_counters();
    layout
        .persist_checkpoint(payload)
        .map_err(DaemonError::new)?;
    append_event(
        layout,
        event(
            run_id,
            "run_finished",
            json!({
                "campaign_id": payload.campaign_id,
                "status": payload.status,
                "stop_reason": payload.stop_reason,
                "tasks_completed": payload.tasks_completed,
                "tasks_skipped_barrier": payload.tasks_skipped,
                "tasks_failed": payload.tasks_failed,
                "subtasks_completed": payload.subtasks_completed,
                "candidate_cost_spent": payload.candidate_cost_spent,
                "promotion_requests": payload.promotion_requests,
                "promoted": payload.promoted,
                "peak_memory_mb": payload.peak_memory_mb,
                "resumed": resumed,
            }),
        ),
    )
    .map_err(DaemonError::new)?;

    let report = render_report(spec, payload, layout);
    atomic_write(&layout.report(), report.as_bytes())
        .map_err(|error| DaemonError::new(format!("write report failed: {error}")))?;
    write_hashes(layout).map_err(DaemonError::new)?;

    Ok(RunOutcome {
        campaign_id: payload.campaign_id.clone(),
        status: payload.status.clone(),
        stop_reason: payload.stop_reason.clone(),
        resumed,
        state_dir: layout.root.display().to_string(),
        report_path: layout.report().display().to_string(),
        hashes_path: layout.hashes().display().to_string(),
        candidate_budget: payload.candidate_budget,
        candidate_cost_spent: payload.candidate_cost_spent,
        tasks_total: payload.tasks.len(),
        tasks_completed: payload.tasks_completed,
        tasks_skipped_barrier: payload.tasks_skipped,
        tasks_failed: payload.tasks_failed,
        subtasks_completed: payload.subtasks_completed,
        promotion_requests: payload.promotion_requests,
        promoted: payload.promoted,
        peak_memory_mb: payload.peak_memory_mb,
    })
}

fn collect_relative_files(dir: &Path, prefix: &str, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let relative = format!("{prefix}/{name}");
        if path.is_dir() {
            collect_relative_files(&path, &relative, out);
        } else if path.is_file() {
            out.push(relative);
        }
    }
}

/// SHA-256 manifest over the immutable campaign artifacts.  Paths are
/// relative, forward-slash separated and sorted so `sha256sum -c` works from
/// the state directory.
fn write_hashes(layout: &StateLayout) -> Result<(), String> {
    let mut relatives: Vec<String> = vec![
        "campaign_spec.json".to_string(),
        "checkpoint.json".to_string(),
        "campaign_events.jsonl".to_string(),
        "CAMPAIGN_REPORT.md".to_string(),
    ];
    let mut nested = Vec::new();
    collect_relative_files(&layout.root.join("tasks"), "tasks", &mut nested);
    collect_relative_files(&layout.root.join("requests"), "requests", &mut nested);
    relatives.extend(nested);
    relatives.sort();
    relatives.dedup();
    let mut text = String::new();
    for relative in relatives {
        let path = layout.root.join(&relative);
        if !path.is_file() {
            continue;
        }
        let digest = file_sha256(&path)?;
        text.push_str(&format!("{digest}  {relative}\n"));
    }
    atomic_write(&layout.hashes(), text.as_bytes())
        .map_err(|error| format!("write hashes.txt failed: {error}"))
}

fn execute_subtask(subtask: &SubtaskSpec, deadline: &Deadline) -> SubtaskOutcome {
    let outcome = match &subtask.kind {
        SubtaskKind::Probe {
            candidate_path,
            max_n,
            ..
        } => run_probe_subtask(Path::new(candidate_path), *max_n, deadline),
        SubtaskKind::Holdout {
            mode,
            candidate_ids,
            candidate_path,
            frozen_manifest,
            max_n,
            ..
        } => run_holdout_subtask(
            mode,
            candidate_ids.as_deref(),
            candidate_path.as_deref(),
            frozen_manifest.as_deref(),
            *max_n,
            deadline,
        ),
        SubtaskKind::InequalityChain {
            target,
            rules,
            max_depth,
            node_budget,
            ..
        } => run_inequality_subtask(target, rules.as_deref(), *max_depth, *node_budget, deadline),
        SubtaskKind::DualRep {
            fixture_path,
            target_domain,
            ..
        } => run_dual_rep_subtask(Path::new(fixture_path), target_domain.as_deref()),
    };
    match outcome {
        Ok((summary, payload)) => SubtaskOutcome::Ok { summary, payload },
        Err(error) => match error {
            LabError::Timeout(message) => SubtaskOutcome::TimedOut(message),
            LabError::Invalid(message) | LabError::Io(message) => {
                SubtaskOutcome::Failed(format!("subtask failed: {message}"))
            }
        },
    }
}

fn run_probe_subtask(
    candidate_path: &Path,
    max_n: u32,
    deadline: &Deadline,
) -> Result<(Value, Value), LabError> {
    deadline.check("probe setup")?;
    let spec = load_candidate_file(candidate_path)?;
    let report = run_probe_with_source(
        &spec,
        max_n,
        DataSplit::Explore,
        &engine_source_sha256(),
        deadline,
    )?;
    let payload = lab_json_to_value(&report);
    let summary = json!({
        "candidate_id": spec.id,
        "probe_type": payload.get("probe_type").cloned().unwrap_or(Value::Null),
        "split": "explore",
        "max_n": max_n,
        "even_n": spec.even_n,
        "roughness_exp": spec.roughness_exp,
        "rough_control_verdict": payload.get("rough_control_verdict").cloned().unwrap_or(Value::Null),
        "report_sha256": payload.get("report_sha256").cloned().unwrap_or(Value::Null),
        "config_sha256": payload.get("config_sha256").cloned().unwrap_or(Value::Null),
        "source_sha256": payload.get("source_sha256").cloned().unwrap_or(Value::Null),
    });
    Ok((summary, payload))
}

fn run_holdout_subtask(
    mode: &str,
    candidate_ids: Option<&[String]>,
    candidate_path: Option<&str>,
    frozen_manifest: Option<&[String]>,
    max_n: Option<u32>,
    deadline: &Deadline,
) -> Result<(Value, Value), LabError> {
    deadline.check("holdout setup")?;
    match mode {
        "bridge" => {
            let mut candidates = default_candidates();
            if let Some(ids) = candidate_ids {
                candidates.retain(|candidate| ids.iter().any(|id| id == &candidate.id));
            }
            let raw = run_bridged_experiment_with_candidates(&candidates, deadline)?;
            let payload = lab_json_to_value(&raw);
            let summary = json!({
                "mode": "bridge",
                "experiment": payload.get("experiment").cloned().unwrap_or(Value::Null),
                "status": payload.get("status").cloned().unwrap_or(Value::Null),
                "calibration_mode": payload.get("calibration_mode").cloned().unwrap_or(Value::Null),
                "canonical_sha256": payload.get("canonical_sha256").cloned().unwrap_or(Value::Null),
                "holdout_verdict": payload.pointer("/holdout/verdict").cloned().unwrap_or(Value::Null),
                "winner_id": payload.pointer("/holdout/winner/id").cloned().unwrap_or(Value::Null),
                "frozen_config_sha256": payload.pointer("/holdout/frozen_config_sha256").cloned().unwrap_or(Value::Null),
                "frozen_before_holdout": payload.pointer("/holdout/frozen_before_holdout").cloned().unwrap_or(Value::Null),
                "holdout_pass_count": payload.pointer("/holdout/holdout_pass_count").cloned().unwrap_or(Value::Null),
                "holdout_row_count": payload.pointer("/holdout/holdout_row_count").cloned().unwrap_or(Value::Null),
                "small_prime_control_verdict": payload.pointer("/holdout/small_prime_control/verdict").cloned().unwrap_or(Value::Null),
            });
            Ok((summary, payload))
        }
        "frozen_probe" => {
            let path = candidate_path.ok_or_else(|| {
                LabError::Invalid("frozen_probe holdout requires candidate_path".into())
            })?;
            let max_n = max_n
                .ok_or_else(|| LabError::Invalid("frozen_probe holdout requires max_n".into()))?;
            let manifest = frozen_manifest.ok_or_else(|| {
                LabError::Invalid("frozen_probe holdout requires frozen_manifest".into())
            })?;
            let spec = load_candidate_file(Path::new(path))?;
            let manifest_text = manifest.join("\n");
            let frozen = FrozenHoldout::from_manifest(&manifest_text)?;
            validate_split_config(DataSplit::Holdout, &spec.config_sha256, Some(&frozen))?;
            let report = run_probe_with_source(
                &spec,
                max_n,
                DataSplit::Holdout,
                &engine_source_sha256(),
                deadline,
            )?;
            let payload = lab_json_to_value(&report);
            let summary = json!({
                "mode": "frozen_probe",
                "candidate_id": spec.id,
                "probe_type": payload.get("probe_type").cloned().unwrap_or(Value::Null),
                "split": payload.get("split").cloned().unwrap_or(Value::Null),
                "max_n": max_n,
                "even_n": spec.even_n,
                "frozen_config_sha256": spec.config_sha256,
                "frozen_manifest_entries": manifest.len(),
                "rough_control_verdict": payload.get("rough_control_verdict").cloned().unwrap_or(Value::Null),
                "report_sha256": payload.get("report_sha256").cloned().unwrap_or(Value::Null),
            });
            Ok((summary, payload))
        }
        other => Err(LabError::Invalid(format!(
            "unsupported holdout mode '{other}'"
        ))),
    }
}

fn rule_from_label(label: &str) -> Result<AnalyticRule, LabError> {
    AnalyticRule::ALL
        .iter()
        .copied()
        .find(|rule| rule.label() == label)
        .ok_or_else(|| LabError::Invalid(format!("unknown v1.1 analytic rule '{label}'")))
}

fn target_from_spec(target: &TargetSpec) -> Result<AnalyticTarget, LabError> {
    let theta = Rational::parse(&target.theta).map_err(LabError::Invalid)?;
    let log_power = Rational::parse(&target.log_power).map_err(LabError::Invalid)?;
    let mut analytic = AnalyticTarget::new(&target.name, theta, log_power);
    if let Some(required_theta) = &target.required_theta {
        analytic = analytic
            .with_required_theta(Rational::parse(required_theta).map_err(LabError::Invalid)?);
    }
    if let Some(required_log_power) = &target.required_log_power {
        analytic = analytic.with_required_log_power(
            Rational::parse(required_log_power).map_err(LabError::Invalid)?,
        );
    }
    Ok(analytic)
}

fn run_inequality_subtask(
    target: &TargetSpec,
    rules: Option<&[String]>,
    max_depth: Option<usize>,
    node_budget: Option<usize>,
    deadline: &Deadline,
) -> Result<(Value, Value), LabError> {
    deadline.check("inequality chain setup")?;
    let analytic_target = target_from_spec(target)?;
    let selected_rules: Vec<AnalyticRule> = match rules {
        Some(labels) => labels
            .iter()
            .map(|label| rule_from_label(label))
            .collect::<Result<Vec<_>, _>>()?,
        None => AnalyticRule::ALL.to_vec(),
    };
    let max_depth = max_depth.unwrap_or(2);
    let node_budget = node_budget.unwrap_or(4096);
    deadline.check("inequality chain search")?;
    let report =
        search_best_inequality_chain(&analytic_target, &selected_rules, max_depth, node_budget)?;
    let payload = lab_json_to_value(&report.to_json());
    let summary = json!({
        "target": target.name,
        "verified_improvement": payload.get("verified_improvement").cloned().unwrap_or(Value::Null),
        "fail_closed": payload.get("fail_closed").cloned().unwrap_or(Value::Null),
        "stop_reason": payload.get("stop_reason").cloned().unwrap_or(Value::Null),
        "replacement_budget_exhausted": payload.get("replacement_budget_exhausted").cloned().unwrap_or(Value::Null),
        "initial_final_exponent": payload.get("initial_final_exponent").cloned().unwrap_or(Value::Null),
        "improved_final_exponent": payload.get("improved_final_exponent").cloned().unwrap_or(Value::Null),
        "gain_theta": payload.get("gain_theta").cloned().unwrap_or(Value::Null),
        "gain_log_power": payload.get("gain_log_power").cloned().unwrap_or(Value::Null),
        "rule_library_size": payload.get("rule_library_size").cloned().unwrap_or(Value::Null),
        "available_rule_count": selected_rules.len(),
        "max_depth": max_depth,
        "node_budget": node_budget,
    });
    Ok((summary, payload))
}

fn run_dual_rep_subtask(
    fixture_path: &Path,
    target_domain: Option<&str>,
) -> Result<(Value, Value), LabError> {
    let raw = fs::read_to_string(fixture_path)
        .map_err(|error| LabError::Io(format!("read dual-rep fixture failed: {error}")))?;
    let fixture = DualRepFixture::from_json(&raw)?;
    let evaluation = evaluate_dual_representations(&fixture, target_domain)?;
    let payload = lab_json_to_value(&evaluation.to_json());
    let summary = json!({
        "fixture_id": payload.get("fixture_id").cloned().unwrap_or(Value::Null),
        "target_domain": payload.get("target_domain").cloned().unwrap_or(Value::Null),
        "representation_count": payload.get("representation_count").cloned().unwrap_or(Value::Null),
        "evaluated_pairs": payload.get("evaluated_pairs").cloned().unwrap_or(Value::Null),
        "compatible": payload.get("compatible").cloned().unwrap_or(Value::Null),
        "step1_strict_equivalence": payload.get("step1_strict_equivalence").cloned().unwrap_or(Value::Null),
        "step2_tool_mapping": payload.get("step2_tool_mapping").cloned().unwrap_or(Value::Null),
        "step3_complementary_controls": payload.get("step3_complementary_controls").cloned().unwrap_or(Value::Null),
        "step4_joint_error_improved": payload.get("step4_joint_error_improved").cloned().unwrap_or(Value::Null),
        "step5_parity_and_r2_audit": payload.get("step5_parity_and_r2_audit").cloned().unwrap_or(Value::Null),
        "r2_tier": payload.get("r2_tier").cloned().unwrap_or(Value::Null),
        "r2_missing_theorems": payload.get("r2_missing_theorems").cloned().unwrap_or(Value::Null),
        "r2_exact_match": payload.get("r2_exact_match").cloned().unwrap_or(Value::Null),
        "integer_transfer_blocked": payload.get("integer_transfer_blocked").cloned().unwrap_or(Value::Null),
        "hallucinated_transfer_prevented": payload.get("hallucinated_transfer_prevented").cloned().unwrap_or(Value::Null),
    });
    Ok((summary, payload))
}

/// Convert the dependency-free `pm-parity-lab` JSON value into serde_json.
pub fn lab_json_to_value(value: &LabJson) -> Value {
    match value {
        LabJson::Null => Value::Null,
        LabJson::Bool(flag) => Value::Bool(*flag),
        LabJson::Int(number) => Value::Number((*number).into()),
        LabJson::Float(number) => serde_json::Number::from_f64(*number)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        LabJson::String(text) => Value::String(text.clone()),
        LabJson::Array(items) => Value::Array(items.iter().map(lab_json_to_value).collect()),
        LabJson::Object(entries) => {
            let mut map = serde_json::Map::new();
            for (key, item) in entries {
                map.insert(key.clone(), lab_json_to_value(item));
            }
            Value::Object(map)
        }
    }
}
