//! Run the selected Linux libtest binaries inside the read-only PG16 test container.
use std::{collections::BTreeSet, env, path::Path, process::Command};

// Minimum passes per group. New tests can join without reducing the existing floor.
const GROUPS: &[(&str, usize)] = &[
    ("pg_migration_integration", 1),
    ("pg_integration", 5),
    ("pg_projects", 8),
    ("pg_account_admin_integration", 3),
    ("pg_queue_integration", 3),
    ("pg_account", 7),
    ("pg_account_web", 7),
];

fn selected_binaries() -> Vec<&'static str> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for &(group, _) in GROUPS {
        let bin = group.split_ascii_whitespace().next().unwrap();
        if seen.insert(bin) {
            out.push(bin);
        }
    }
    out
}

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
    let args: Vec<String> = env::args().skip(1).collect();
    if args.as_slice() == ["--list-binaries"] {
        for bin in selected_binaries() {
            println!("{bin}");
        }
        return Ok(());
    }
    if !args.is_empty() {
        return Err(format!(
            "unexpected arguments {:?} (expected none or --list-binaries)",
            args
        ));
    }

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

    #[test]
    fn lists_unique_selected_binaries_in_order() {
        let bins = selected_binaries();
        assert_eq!(bins.len(), 7);
        assert_eq!(bins[0], "pg_migration_integration");
        assert_eq!(bins[6], "pg_account_web");
    }
}
