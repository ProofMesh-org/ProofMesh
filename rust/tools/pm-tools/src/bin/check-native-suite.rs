//! Run the selected Linux libtest binaries inside the read-only PG16 test container.
use std::{path::Path, process::Command};

// Minimum passes per group. New tests can join without reducing the existing floor.
const GROUPS: &[(&str, usize)] = &[
    ("event_replay_cli", 1),
    ("archive_capacity_cli", 5),
    (
        "archive_drill --exact synthetic_cross_node_archive_drill",
        1,
    ),
    ("pm-host checkpoint_sink::tests::", 4),
    ("archive_inspect", 12),
    (
        "mcp_service input_validation_parity_tokens_paired_submission_fragments_and_modules",
        1,
    ),
    ("live_parity", 2),
    ("pg_migration_integration", 1),
    (
        "pm_domain --exact account::tests::goldbach_draft_roles_preserve_the_primary_member_role",
        1,
    ),
    ("pm_domain goldbach_gap::tests::", 8),
    ("pm_domain goldbach_policy::tests::", 11),
    ("pm_domain goldbach_retry::tests::", 5),
    ("pm_domain goldbach_sync::tests::", 1),
    ("pg_goldbach_import", 3),
    ("pg_goldbach_intent", 1),
    ("pg_goldbach_receipt", 1),
    ("pg_goldbach_sync", 9),
    ("pg_integration", 5),
    ("pg_account_admin_integration", 1),
    ("pg_planner_settings_integration", 1),
    ("pg_nodes_cas_integration", 4),
    ("pg_queue_integration", 3),
    (
        "pm-host prover_disconnect_returns_committed_stop_while_notices_are_locked",
        1,
    ),
];

fn passed(_group: &str, floor: usize, output: &str) -> Result<(usize, usize), String> {
    let mut summaries = output
        .lines()
        .filter(|line| line.starts_with("test result: "));
    let line = summaries.next().ok_or("missing test summary")?;
    if summaries.next().is_some() {
        return Err("multiple test summaries".into());
    }
    let count = line
        .strip_prefix("test result: ok. ")
        .and_then(|tail| tail.split_once(" passed; "))
        .filter(|(_, rest)| rest.starts_with("0 failed; 0 ignored;"))
        .and_then(|(n, _)| n.parse::<usize>().ok())
        .ok_or_else(|| format!("unexpected failure or ignore count: {line}"))?;
    if count < floor || count == 0 {
        return Err(format!("expected at least {floor} passes, got {count}"));
    }
    Ok((count, 0))
}

fn main() -> Result<(), String> {
    let mut total = 0;
    let mut ignored = 0;
    for &(group, floor) in GROUPS {
        let mut args = group.split_ascii_whitespace();
        let binary = args.next().unwrap();
        println!("Running {group}");
        let output = Command::new(Path::new("/suite").join(binary))
            .args(["--test-threads=1", "--format=pretty", "--color=never"])
            .args(args)
            .stderr(std::process::Stdio::inherit())
            .output()
            .map_err(|e| format!("{group}: {e}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        print!("{stdout}");
        if !output.status.success() {
            return Err(format!("{group}: {}", output.status));
        }
        let (successes, skips) =
            passed(group, floor, &stdout).map_err(|e| format!("{group}: {e}"))?;
        total += successes;
        ignored += skips;
    }
    println!(
        "Native shared suite: {} groups, {total} passed, {ignored} ignored",
        GROUPS.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_reduced_failed_and_ambiguous_runs() {
        let ok = "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out";
        assert_eq!(passed("sample", 2, ok), Ok((2, 0)));
        assert!(passed("sample", 3, ok).is_err());
        for invalid in [
            String::new(),
            ok.replace("2 passed", "0 passed"),
            ok.replace("0 failed", "1 failed"),
            ok.replace("ok.", "FAILED."),
            format!("{ok}\n{ok}"),
        ] {
            assert!(passed("sample", 1, &invalid).is_err());
        }
    }

    #[test]
    fn rejects_any_ignored_test() {
        let ignored = "test result: ok. 8 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out";
        assert!(passed("other", 8, ignored).is_err());
        assert!(passed("probe", 8, ignored).is_err());
    }
}
