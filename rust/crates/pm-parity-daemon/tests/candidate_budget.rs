use pm_parity_daemon::{run_campaign, RunOptions};
use serde_json::json;
use std::fs;

#[test]
fn candidate_budget_stops_at_u64_max() {
    let dir = std::env::temp_dir().join(format!("pm-budget-max-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let spec = dir.join("campaign.json");
    let subtask = |id: &str, cost: u64| {
        json!({
            "subtask_id": id, "kind": "dual_rep", "candidate_cost": cost,
            "fixture_path": concat!(env!("CARGO_MANIFEST_DIR"),
                "/../pm-parity-lab/tests/fixtures/lichtman_2612_01398v1.json"),
            "target_domain": "FunctionFieldLargeShift",
        })
    };
    let campaign = json!({
        "schema_version": 1, "campaign_id": "budget-max", "candidate_budget": u64::MAX,
        "tasks": [{
            "task_id": "budget", "family_id": "budget-family",
            "parity_class": "level_of_dist_gt_half",
            "route_description": "finite combinatorial parallelogram identity on a rectangular grid",
            "subtasks": [subtask("first", u64::MAX), subtask("second", 1)],
        }],
    });
    fs::write(&spec, campaign.to_string()).unwrap();
    let outcome = run_campaign(
        &spec,
        &dir.join("state"),
        &RunOptions {
            max_seconds: 60,
            max_memory_mb: 4096,
        },
    );
    fs::remove_dir_all(dir).unwrap();
    let outcome = outcome.unwrap();
    assert_eq!(outcome.status, "candidate_budget_exhausted");
    assert_eq!(outcome.subtasks_completed, 1);
    assert_eq!(outcome.candidate_cost_spent, u64::MAX);
}
