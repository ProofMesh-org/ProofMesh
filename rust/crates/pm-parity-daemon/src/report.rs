//! Human-readable `CAMPAIGN_REPORT.md` rendering.

use crate::fsio::now_unix_ms;
use crate::spec::CampaignSpec;
use crate::state::{CheckpointPayload, StateLayout, STATUS_COMPLETED};
use std::fmt::Write as _;

fn escape_cell(value: &str) -> String {
    value.replace('|', "\\|").replace('\n', " ")
}

/// Render the campaign battle report from durable checkpoint state.  The
/// report is regenerated on every invocation; it never claims a promotion.
pub fn render_report(
    spec: &CampaignSpec,
    payload: &CheckpointPayload,
    layout: &StateLayout,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Parity Research Campaign Report — `{}`",
        payload.campaign_id
    );
    let _ = writeln!(out);
    if !spec.description.trim().is_empty() {
        let _ = writeln!(out, "{}", spec.description.trim());
        let _ = writeln!(out);
    }
    let _ = writeln!(
        out,
        "- Daemon: `pm-parity-daemon` v{} (E5 unattended campaign daemon, #725)",
        crate::state::DAEMON_VERSION
    );
    let _ = writeln!(out, "- Campaign status: **{}**", payload.status);
    let _ = writeln!(
        out,
        "- Stop reason: {}",
        payload
            .stop_reason
            .as_deref()
            .map(|reason| format!("`{reason}`"))
            .unwrap_or_else(|| "none (completed)".to_string())
    );
    let _ = writeln!(
        out,
        "- Invocations recorded in checkpoint: {}",
        payload.run_count
    );
    let _ = writeln!(
        out,
        "- Checkpoint updated at (unix ms): {}",
        payload.updated_at_unix_ms
    );
    let _ = writeln!(out, "- Report rendered at (unix ms): {}", now_unix_ms());
    let _ = writeln!(
        out,
        "- State directory: `{}` (paths below are relative to it)",
        layout.root.display()
    );
    let _ = writeln!(out, "- Campaign spec SHA-256: `{}`", payload.spec_sha256);
    let _ = writeln!(
        out,
        "- Candidate budget: {} / cost spent: {}",
        payload.candidate_budget, payload.candidate_cost_spent
    );
    let _ = writeln!(
        out,
        "- Per-invocation guards: `max_seconds={}`, `max_memory_mb={}`",
        payload.limits.max_seconds, payload.limits.max_memory_mb
    );
    let _ = writeln!(
        out,
        "- Peak process memory observed: {} MiB",
        payload.peak_memory_mb
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "## Promotion redline");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Every request packet is a **proposal awaiting reflector sign-off**. The daemon never promotes, approves, merges or self-certifies anything: `requires_reflector_signoff` is `true`, `promoted` is `false`, and the daemon's promoted count is **{}**.",
        payload.promoted
    );
    let _ = writeln!(
        out,
        "Request packets live under `requests/` and follow the `validate_parity_promotion` candidate schema (plus `requires_reflector_signoff` / `promoted` annotations). A reflector must run `validate_parity_promotion` themselves before any promotion."
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "## Queue summary");
    let _ = writeln!(out);
    let _ = writeln!(out, "| task | family | candidate | parity class | shift regime | state | barrier | subtasks | request |");
    let _ = writeln!(
        out,
        "| --- | --- | --- | --- | --- | --- | --- | --- | --- |"
    );
    for task in &payload.tasks {
        let spec_task = spec
            .tasks
            .iter()
            .find(|candidate| candidate.task_id == task.task_id);
        let candidate_id = spec_task
            .map(|candidate| candidate.resolved_candidate_id(&spec.campaign_id))
            .unwrap_or_default();
        let parity_class = spec_task
            .map(|candidate| candidate.parity_class.as_str())
            .unwrap_or("");
        let shift_regime = spec_task
            .and_then(|candidate| candidate.shift_regime.as_deref())
            .unwrap_or("—");
        let barrier = match &task.barrier {
            None => "not checked".to_string(),
            Some(barrier) if barrier.red_flag => format!(
                "**SKIPPED** hits: {}",
                barrier
                    .hit_ids
                    .iter()
                    .zip(barrier.hit_status_classes.iter())
                    .map(|(id, class)| format!("`{id}` [{class}]"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Some(_) => "clean".to_string(),
        };
        let subtasks_done = task
            .subtasks
            .iter()
            .filter(|subtask| subtask.state == STATUS_COMPLETED)
            .count();
        let request = task
            .request_rel_path
            .as_deref()
            .map(|path| format!("`{path}`"))
            .unwrap_or_else(|| "—".to_string());
        let _ = writeln!(
            out,
            "| `{}` | `{}` | `{}` | `{}` | `{}` | {} | {} | {}/{} | {} |",
            task.task_id,
            spec_task
                .map(|candidate| candidate.family_id.as_str())
                .unwrap_or(""),
            escape_cell(&candidate_id),
            parity_class,
            shift_regime,
            task.state,
            barrier,
            subtasks_done,
            task.subtasks.len(),
            request
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "## Tasks");
    let _ = writeln!(out);
    for task in &payload.tasks {
        let _ = writeln!(out, "### `{}`", task.task_id);
        let _ = writeln!(out);
        if let Some(spec_task) = spec
            .tasks
            .iter()
            .find(|candidate| candidate.task_id == task.task_id)
        {
            if !spec_task.title.trim().is_empty() {
                let _ = writeln!(out, "- Title: {}", spec_task.title.trim());
            }
            if !spec_task.target_problem.trim().is_empty() {
                let _ = writeln!(out, "- Target problem: {}", spec_task.target_problem.trim());
            }
        }
        let _ = writeln!(out, "- State: `{}`", task.state);
        if let Some(error) = &task.error {
            let _ = writeln!(out, "- Error: {}", escape_cell(error));
        }
        if let Some(barrier) = &task.barrier {
            let _ = writeln!(
                out,
                "- Barrier pre-flight: red_flag={}, hits=[{}], ledger snapshot `{}` (pinned commit `{}`), report `{}`",
                barrier.red_flag,
                barrier
                    .hit_ids
                    .iter()
                    .zip(barrier.hit_status_classes.iter())
                    .map(|(id, class)| format!("{id}[{class}]"))
                    .collect::<Vec<_>>()
                    .join(", "),
                barrier.ledger_snapshot_sha256,
                barrier.ledger_pinned_commit,
                barrier.report_rel_path
            );
        }
        let _ = writeln!(out, "- Subtasks:");
        for subtask in &task.subtasks {
            let _ = writeln!(
                out,
                "  - `{}` ({}, cost {}): state={}{}",
                subtask.subtask_id,
                subtask.kind,
                subtask.candidate_cost,
                subtask.state,
                subtask
                    .error
                    .as_deref()
                    .map(|error| format!(" — {}", escape_cell(error)))
                    .unwrap_or_default()
            );
            if let Some(summary) = &subtask.summary {
                if let Some(verdict) = summary
                    .get("rough_control_verdict")
                    .and_then(|value| value.as_str())
                {
                    let _ = writeln!(out, "    - rough_control_verdict: `{verdict}`");
                }
                if let Some(verdict) = summary
                    .get("holdout_verdict")
                    .and_then(|value| value.as_str())
                {
                    let _ = writeln!(out, "    - holdout_verdict: `{verdict}`");
                }
                if let Some(winner) = summary.get("winner_id").and_then(|value| value.as_str()) {
                    let _ = writeln!(out, "    - holdout winner: `{winner}`");
                }
                if let Some(improved) = summary
                    .get("verified_improvement")
                    .and_then(|value| value.as_bool())
                {
                    let _ = writeln!(out, "    - verified_improvement: `{improved}`");
                }
                if let Some(compatible) =
                    summary.get("compatible").and_then(|value| value.as_bool())
                {
                    let _ = writeln!(out, "    - dual_rep compatible: `{compatible}`");
                }
            }
        }
        if let Some(request) = &task.request_rel_path {
            let _ = writeln!(out, "- Promotion request: `{request}` (requires_reflector_signoff=true, promoted=false)");
        }
        let _ = writeln!(out);
    }
    let _ = writeln!(out, "## Aggregate counts");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "- Tasks: {} total, {} completed, {} barrier-skipped, {} failed",
        payload.tasks.len(),
        payload.tasks_completed,
        payload.tasks_skipped,
        payload.tasks_failed
    );
    let _ = writeln!(out, "- Subtasks completed: {}", payload.subtasks_completed);
    let _ = writeln!(
        out,
        "- Candidate budget: {}/{}",
        payload.candidate_cost_spent, payload.candidate_budget
    );
    let _ = writeln!(
        out,
        "- Promotion request packets written: {} (promoted by daemon: {})",
        payload.promotion_requests, payload.promoted
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "## Artifacts");
    let _ = writeln!(out);
    let _ = writeln!(out, "- `campaign_spec.json` — stored normalized copy of the campaign spec (digest pinned in checkpoint)");
    let _ = writeln!(out, "- `checkpoint.json` — self-verifying sealed checkpoint (atomic write-tmp + rename, SHA-256 of canonical payload)");
    let _ = writeln!(out, "- `campaign_events.jsonl` — append-only audit trail");
    let _ = writeln!(
        out,
        "- `tasks/<task>/<subtask>.json` — raw subtask evidence (verbatim pm-parity-lab output)"
    );
    let _ = writeln!(
        out,
        "- `tasks/<task>/barrier.json` — shared ledger barrier report"
    );
    let _ = writeln!(
        out,
        "- `tasks/<task>/evidence.json` — canonical source evidence (`source_sha256`)"
    );
    let _ = writeln!(
        out,
        "- `tasks/<task>/task_summary.json` — task report (`report_sha256`)"
    );
    let _ = writeln!(
        out,
        "- `requests/<candidate>.json` — sign-off-only promotion request packet"
    );
    let _ = writeln!(
        out,
        "- `hashes.txt` — SHA-256 manifest of the immutable artifacts (sorted relative paths)"
    );
    let _ = writeln!(out);
    let status = payload.status.as_str();
    let failed = payload.tasks_failed > 0;
    if status == crate::state::RUN_COMPLETED && !failed {
        let _ = writeln!(
            out,
            "**All tasks reached a terminal state; no task was auto-promoted.**"
        );
    } else if failed {
        let _ = writeln!(
            out,
            "**Campaign stopped with failed tasks; see the task table and event log.**"
        );
    } else if payload.stop_reason.is_some() {
        let _ = writeln!(out, "**Campaign stopped early by a resource circuit breaker; resume with `resume-campaign --state-dir <dir>`.**");
    } else {
        let _ = writeln!(
            out,
            "**Campaign is not complete; resume with `resume-campaign --state-dir <dir>`.**"
        );
    }
    out
}
