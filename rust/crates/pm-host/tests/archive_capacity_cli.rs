#![cfg(unix)]

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

fn host_command() -> Command {
    let binary = std::env::var_os("PM_NATIVE_TEST_DIR")
        .map(|dir| Path::new(&dir).join("host-cli"))
        .unwrap_or_else(|| Path::new(env!("CARGO_BIN_EXE_pm-host")).to_owned());
    Command::new(binary)
}

const BUDGET: &str = "4294967296";
const RESERVE: u64 = 2 << 20;

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn fixture(label: &str) -> Fixture {
    let root = std::env::temp_dir();
    fs::create_dir_all(&root).unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = root.join(format!("PRIVATE-{label}-{}-{nonce}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    Fixture(dir)
}

fn capacity() -> Command {
    let mut cmd = host_command();
    // Inspection must work even when the async runtime could not start.
    cmd.env_clear()
        .env("TOKIO_WORKER_THREADS", "0")
        .arg("--archive-capacity");
    cmd
}

fn success(dir: &Path, budget: &str) -> Value {
    let output = capacity().arg(dir).arg(budget).output().unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        std::str::from_utf8(&output.stdout).unwrap().lines().count(),
        1
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report.as_object().unwrap().values().all(Value::is_u64));
    report
}

fn failure(output: Output, message: &str) {
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let error = std::str::from_utf8(&output.stderr).unwrap();
    assert!(error.contains(message));
    assert!(!error.contains("PRIVATE"));
    assert_eq!(error.lines().count(), 1);
}

#[test]
fn only_counters_are_printed_and_the_archive_is_unchanged() {
    let root = fixture("archive");
    let dir = root.0.clone();
    let sealed = b"PRIVATE sealed data\n";
    let active = b"PRIVATE unfinished tail";
    fs::write(dir.join("segment-00000000000000000001-10-20.jsonl"), sealed).unwrap();
    fs::write(dir.join("segment-00000000000000000002.open"), active).unwrap();
    fs::write(dir.join("PRIVATE-other"), b"ignored").unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
    let snapshot = || {
        let stamp = |m: fs::Metadata| {
            (
                m.ino(),
                m.mode(),
                m.ctime(),
                m.ctime_nsec(),
                m.modified().unwrap(),
            )
        };
        let mut files = BTreeMap::new();
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            files.insert(
                entry.file_name(),
                (
                    stamp(entry.metadata().unwrap()),
                    fs::read(entry.path()).unwrap(),
                ),
            );
        }
        (stamp(fs::metadata(&dir).unwrap()), files)
    };
    let before = snapshot();
    let report = success(&dir, BUDGET);
    assert_eq!(before, snapshot());
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();

    let total = report["volume_total_bytes"].as_u64().unwrap();
    let available = report["volume_available_bytes"].as_u64().unwrap();
    assert!(total > 0 && available <= total);
    let used = (sealed.len() + active.len()) as u64;
    let budget = BUDGET.parse::<u64>().unwrap();
    let logical = budget - RESERVE - used;
    assert_eq!(
        report,
        json!({
            "budget_bytes": budget, "sealed_segments": 1, "sealed_bytes": sealed.len(),
            "active_segments": 1, "active_bytes": active.len(), "reserve_bytes": 0,
            "used_bytes": used, "logical_headroom_bytes": logical,
            "volume_total_bytes": total, "volume_available_bytes": available,
            "headroom_bytes": logical.min(available.saturating_sub(RESERVE)),
            "budget_warning": 0, "volume_warning": u8::from(available <= total / 10),
        })
    );
}

#[test]
fn non_utf8_paths_and_empty_segments_preserve_numeric_output() {
    let parent = fixture("parent");
    let dir = parent.0.join(OsStr::from_bytes(b"PRIVATE-\xff"));
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let empty = success(&dir, "18446744073709551615");
    assert_eq!(empty["budget_bytes"], u64::MAX);
    assert_eq!(empty["active_segments"], 0);
    assert_eq!(empty["active_bytes"], 0);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);

    fs::File::create_new(dir.join("segment-00000000000000000002.open")).unwrap();
    fs::File::create_new(dir.join("state.reserve"))
        .unwrap()
        .set_len(RESERVE)
        .unwrap();
    let initialized = success(&dir, BUDGET);
    assert_eq!(initialized["active_segments"], 1);
    assert_eq!(initialized["active_bytes"], 0);
    assert_eq!(initialized["reserve_bytes"], RESERVE);
    assert_eq!(initialized["used_bytes"], RESERVE);

    // A metadata-only synthetic segment leaves one byte of logical headroom.
    fs::File::create_new(dir.join("segment-00000000000000000001-0-1.jsonl"))
        .unwrap()
        .set_len(16 << 20)
        .unwrap();
    let tight = success(&dir, "18874369");
    assert_eq!(tight["budget_warning"], 1);
    assert_eq!(tight["logical_headroom_bytes"], 1);
}

#[test]
fn strict_arguments_fail_without_echoing_inputs_or_falling_through() {
    const USAGE: &str = "usage: pm-host --archive-capacity DIR BUDGET_BYTES";
    let root = fixture("args");
    let dir = root.0.clone();
    failure(capacity().output().unwrap(), USAGE);
    failure(capacity().arg(&dir).output().unwrap(), USAGE);
    failure(capacity().args(["", BUDGET]).output().unwrap(), USAGE);
    failure(
        capacity()
            .arg(&dir)
            .args([BUDGET, "PRIVATE-extra"])
            .output()
            .unwrap(),
        USAGE,
    );
    for invalid in [
        "",
        "0",
        "18874368",
        "-1",
        "+4294967296",
        "4294967296 ",
        "18446744073709551616",
        "PRIVATE-budget",
    ] {
        failure(capacity().arg(&dir).arg(invalid).output().unwrap(), USAGE);
    }
    failure(
        capacity()
            .arg(&dir)
            .arg(OsStr::from_bytes(b"PRIVATE-\xff"))
            .output()
            .unwrap(),
        USAGE,
    );
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
}

#[test]
fn inspection_errors_hide_paths_and_never_initialize_or_repair() {
    const FAILED: &str = "archive capacity inspection failed";
    let root = fixture("errors");
    let dir = root.0.clone();
    let missing = dir.join("PRIVATE-missing");
    failure(
        capacity().arg(&missing).arg(BUDGET).output().unwrap(),
        FAILED,
    );
    assert!(!missing.exists());
    let malformed = dir.join("segment-PRIVATE-name.jsonl");
    fs::write(&malformed, b"PRIVATE-content").unwrap();
    failure(capacity().arg(&dir).arg(BUDGET).output().unwrap(), FAILED);
    assert_eq!(fs::read(&malformed).unwrap(), b"PRIVATE-content");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
}

#[test]
fn capacity_flag_is_only_a_command_in_first_position() {
    // Invalid arguments stop each mode before it opens any data source.
    for (mode, usage) in [
        ("--reconcile-upload", "usage: pm-host --reconcile-upload"),
        ("--replay-events", "usage: pm-host --replay-events"),
        ("--migrate", "usage: pm-host [--migrate|migrate]"),
        ("migrate", "usage: pm-host [--migrate|migrate]"),
    ] {
        let output = host_command()
            .env_clear()
            .env("TOKIO_WORKER_THREADS", "1")
            .args([mode, "--archive-capacity"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(std::str::from_utf8(&output.stderr).unwrap().contains(usage));
    }
}
