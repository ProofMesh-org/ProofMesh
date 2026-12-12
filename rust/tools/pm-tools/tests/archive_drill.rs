//! Synthetic fixed-clock incident drill. The executable under test is the shipped CLI.
use pm_domain::event_stream::event_id;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

const START: u64 = 1_767_225_600_000; // 2026-01-01T00:00:00Z
const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;
const NODES: [(&str, &str); 3] = [
    ("host", "pm-host"),
    ("worker", "pm-worker"),
    ("gateway", "goldbach-gateway"),
];
const TRACE: &str = include_str!("../../../../contracts/events/trace.jsonl");

fn segment(root: &Path, node: &str, hour: u64) -> PathBuf {
    let seq = hour + 1;
    if hour == 25 {
        return root.join(node).join(format!("segment-{seq:020}.open"));
    }
    let first = START + hour * HOUR;
    let last = first + 59 * MINUTE;
    root.join(node)
        .join(format!("segment-{seq:020}-{first}-{last}.jsonl"))
}
fn append(path: &Path, row: &Value) {
    writeln!(
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap(),
        "{row}"
    )
    .unwrap();
}
fn marker(service: &str, minute: u64) -> Value {
    let time = START + minute * MINUTE;
    json!({
        "schema":"pm.event.v2", "stream":"metric", "stage":"queue.depth", "service":service,
        "event_id":expected_id(service,minute), "source_ms":time, "stored_ms":time,
        "detail":{"queue_depth":minute}
    })
}
fn expected_id(service: &str, minute: u64) -> String {
    event_id(service, &format!("minute-{minute}"))
}
fn active(root: &Path, node: &str, hour: u64) -> PathBuf {
    root.join(node)
        .join(format!("segment-{:020}.open", hour + 1))
}
fn prepare(root: &Path) -> Vec<Value> {
    for (node, _) in NODES {
        fs::create_dir(root.join(node)).unwrap();
    }
    // The frozen F1 cross-service fixture is replayed in hour 23, before the lost segment is removed.
    let mut chain: Vec<Value> = TRACE
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .filter(|v: &Value| v.get("task_id").is_some())
        .collect();
    for (index, row) in chain.iter_mut().enumerate() {
        let ms = START + 23 * HOUR + 30 * MINUTE + 1000 + 100 * index as u64;
        row["stored_ms"] = json!(ms);
        row["source_ms"] = json!(ms - 5);
    }
    for minute in 0..=1500 {
        let hour = minute / 60;
        for (node, service) in NODES {
            if hour > 0 && minute % 60 == 0 {
                fs::rename(active(root, node, hour - 1), segment(root, node, hour - 1)).unwrap();
            }
            append(&active(root, node, hour), &marker(service, minute));
        }
        if minute == 23 * 60 + 30 {
            for row in &chain {
                let (node, _) = NODES
                    .iter()
                    .find(|(_, svc)| row["service"] == *svc)
                    .unwrap();
                append(&active(root, node, hour), row);
            }
        }
    }
    // The manifest is derived from the intended schedule and original chain, independently of the volume scan.
    let mut manifest = fs::File::create(root.join("expected.ids")).unwrap();
    for n in 60..1500 {
        for (_, service) in NODES {
            writeln!(manifest, "{}", expected_id(service, n)).unwrap();
        }
    }
    for row in &chain {
        writeln!(manifest, "{}", row["event_id"].as_str().unwrap()).unwrap();
    }
    chain
}

enum Runner {
    Local,
    Container(String),
}
impl Runner {
    fn query(&self, root: &Path, extra: &[&str], expected_code: i32) -> Value {
        let bin = std::env::var_os("PM_NATIVE_TEST_DIR")
            .map(|dir| Path::new(&dir).join("pm-archive-inspect"))
            .unwrap_or_else(|| Path::new(env!("CARGO_BIN_EXE_pm-archive-inspect")).to_owned());
        let (mut cmd, mount) = match self {
            Self::Local => (Command::new(bin), root),
            Self::Container(image) => {
                let mut c = Command::new("podman");
                c.args([
                    "run",
                    "--rm",
                    "--pull=never",
                    "--network=none",
                    "--read-only",
                    "--cap-drop=all",
                    "--security-opt=no-new-privileges",
                ])
                .arg("-v")
                .arg(format!("{}:/incident:ro,Z", root.display()))
                .args(["--entrypoint=/incident/inspect", image]);
                (c, Path::new("/incident"))
            }
        };
        for (node, _) in NODES {
            cmd.arg("--node")
                .arg(format!("{node}={}", mount.join(node).display()));
        }
        cmd.args([
            "--from",
            "2026-01-01T01:00:00Z",
            "--until",
            "2026-01-02T01:00:00Z",
        ]);
        if extra.is_empty() {
            cmd.arg("--expected-ids")
                .arg(mount.join("expected.ids"))
                .args(["--limit", "0"]);
        } else {
            cmd.args(extra);
        }
        let out = cmd.output().expect("run offline archive CLI");
        assert_eq!(
            out.status.code(),
            Some(expected_code),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["exit_code"], expected_code);
        report
    }
}
fn drill(runner: Runner) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let chain = prepare(root);
    if matches!(runner, Runner::Container(_)) {
        fs::copy(
            env!("CARGO_BIN_EXE_pm-archive-inspect"),
            root.join("inspect"),
        )
        .unwrap();
    }
    let clean = runner.query(root, &[], 0);
    assert_eq!(clean["expected_ids"], 4326);
    assert_eq!(clean["unique_matching_ids"], 4326);
    assert_eq!(clean["missing_ids"], 0);
    assert_eq!(clean["findings"]["duplicates"], 0);
    for (node, _) in NODES {
        assert_eq!(clean["nodes"][node]["segments"], json!([[1, 26]]));
    }
    let filtered = runner.query(
        root,
        &[
            "--task-id",
            "task-1",
            "--job-id",
            "job-1",
            "--trace-id",
            "trace-1",
        ],
        0,
    );
    for (row, expected) in filtered["rows"].as_array().unwrap().iter().zip(&chain) {
        assert_eq!(row["event"], *expected);
        let (node, _) = NODES
            .iter()
            .find(|(_, svc)| expected["service"] == *svc)
            .unwrap();
        assert_eq!(row["location"]["node"], *node);
        assert_eq!(row["location"]["segment"], 24);
    }
    assert_eq!(filtered["matched_rows"], 6);
    assert_eq!(filtered["rows"][5]["event"]["detail"]["state"], "ACCEPTED");
    assert_eq!(
        filtered["rows"][5]["event"]["outbox_key"],
        filtered["rows"][4]["event"]["outbox_key"]
    );
    assert_eq!(
        runner.query(root, &["--task-id", "no-such-task"], 1)["matched_rows"],
        0
    );
    // Remove only the test-owned worker segment for hour 9. Append a damaged tail and replay one receipt.
    fs::remove_file(segment(root, "worker", 9)).unwrap();
    let active = segment(root, "gateway", 25);
    let mut broken = fs::read(&active).unwrap();
    broken.extend_from_slice(b"invalid-json\npartial");
    OpenOptions::new()
        .append(true)
        .open(&active)
        .unwrap()
        .write_all(b"invalid-json\npartial")
        .unwrap();
    let mut slots = vec![0; 2048 * 2];
    let text = chain.last().unwrap().to_string();
    slots[0] = 1;
    slots[1..=text.len()].copy_from_slice(text.as_bytes());
    slots[text.len() + 1] = b'\n';
    fs::write(root.join("gateway/state.reserve"), slots).unwrap();
    let damaged = runner.query(root, &[], 3);
    let expected: BTreeSet<_> = (9 * 60..10 * 60)
        .map(|n| expected_id("pm-worker", n))
        .collect();
    let missing: BTreeSet<_> = damaged["missing_id_sample"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(missing, expected);
    assert_eq!(damaged["missing_ids"], 60);
    assert_eq!(damaged["unique_matching_ids"], 4266);
    assert_eq!(damaged["matched_rows"], 4267);
    assert_eq!(damaged["nodes"]["worker"]["gaps"], json!([[10, 10]]));
    assert_eq!(damaged["findings"]["duplicates"], 1);
    assert_eq!(
        damaged["duplicate_samples"][0]["event_id"],
        chain[5]["event_id"]
    );
    assert_eq!(damaged["findings"]["torn_tails"], 1);
    assert_eq!(damaged["findings"]["bad_rows"], 1);
    assert_eq!(fs::read(active).unwrap(), broken);
    fs::rename(root.join("gateway"), root.join("unmounted")).unwrap();
    let missing = runner.query(root, &["--task-id", "task-1"], 4);
    assert_eq!(missing["findings"]["io_errors"], 1);
    println!("clean 0: 4320 minute IDs + 6 chain IDs; task 0: six events; absent task 1; damaged 3: 60 missing minute IDs, 1 duplicate, 1 bad line, 1 torn tail; missing gateway 4");
}
#[test]
fn synthetic_cross_node_archive_drill() {
    drill(Runner::Local);
}
#[test]
#[ignore = "requires rootless Podman and an already installed compatible image"]
fn synthetic_cross_node_archive_drill_offline_container() {
    let image = std::env::var("PM_ARCHIVE_DRILL_IMAGE")
        .unwrap_or_else(|_| "docker.io/library/debian:trixie".into());
    assert!(
        Command::new("podman")
            .args(["image", "exists", &image])
            .status()
            .unwrap()
            .success(),
        "install a compatible image separately; this drill never pulls"
    );
    drill(Runner::Container(image));
}
