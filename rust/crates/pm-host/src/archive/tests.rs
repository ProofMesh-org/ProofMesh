use super::*;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "pm-archive-{}-{}-{}",
            std::process::id(),
            now_ms().unwrap(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        DirBuilder::new().mode(0o700).create(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
fn marker(id: u64, state: bool) -> String {
    let mut v: Value = serde_json::from_str(
        include_str!("../../../../../contracts/events/trace.jsonl")
            .lines()
            .nth(usize::from(state))
            .unwrap(),
    )
    .unwrap();
    v["event_id"] = json!(format!("{id:064x}"));
    v["source_ms"] = json!(if id.is_multiple_of(2) { 0 } else { u64::MAX });
    v["stored_ms"] = Value::Null;
    v.to_string()
}
fn rows(dir: &Path) -> Vec<Value> {
    let mut paths: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("segment-")
        })
        .collect();
    paths.sort();
    paths
        .into_iter()
        .flat_map(|p| {
            fs::read_to_string(p)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect::<Vec<_>>()
        })
        .collect()
}
fn ids(dir: &Path) -> BTreeSet<u64> {
    rows(dir)
        .iter()
        .map(|v| u64::from_str_radix(v["event_id"].as_str().unwrap(), 16).unwrap())
        .collect()
}

#[test]
fn retention_uses_local_commit_time_after_rollback_and_across_utc_days() {
    let d = Temp::new();
    let mut a = Archive::open_with(&d.0, 65536, 10000, 2).unwrap();
    let last = DAY - 1;
    a.append_at(marker(1, false).as_bytes(), last - 10).unwrap();
    a.append_at(marker(2, false).as_bytes(), last).unwrap();
    a.append_at(marker(3, false).as_bytes(), last - HOUR)
        .unwrap();
    a.append_at(marker(4, false).as_bytes(), DAY).unwrap();
    assert_eq!(rows(&d.0)[2]["stored_ms"], last);
    drop(a);
    let mut a = Archive::open_with(&d.0, 65536, 10000, 2).unwrap();
    for age in [DAY - 1000, DAY, DAY + GRACE - 1] {
        a.maintain_at(last + age).unwrap();
        assert_eq!(ids(&d.0), BTreeSet::from([1, 2, 3, 4]));
    }
    a.maintain_at(last + DAY + GRACE).unwrap();
    assert_eq!(ids(&d.0), BTreeSet::from([4]));
    a.maintain_at(DAY * 2 + GRACE).unwrap();
    assert!(ids(&d.0).is_empty());
    assert!(d.0.join(segment_name(a.active.seq)).exists());
}

#[test]
fn budget_keeps_critical_records_replayable_and_accounts_for_gaps() {
    let d = Temp::new();
    let opts = || Archive::open_with(&d.0, 4096 + 2400, 800, 2).unwrap();
    let mut a = opts();
    let mut keep = BTreeSet::new();
    let mut next = 1;
    while a.append_at(marker(next, false).as_bytes(), 10).unwrap() == Receipt::Stored {
        keep.insert(next);
        next += 1;
    }
    assert!(!a.sealed.is_empty());
    assert_eq!(a.drops, Some((10, 10, 1)));
    assert_eq!(ids(&d.0), keep);
    assert_eq!(
        a.append_at(marker(100, true).as_bytes(), 20).unwrap(),
        Receipt::Reserved
    );
    assert_eq!(
        a.append_at(marker(101, true).as_bytes(), 21).unwrap(),
        Receipt::Reserved
    );
    assert!(no_space(
        &a.append_at(marker(102, true).as_bytes(), 22).unwrap_err()
    ));
    drop(a);
    let mut a = opts();
    assert_eq!(a.pending.len(), 2);
    assert!(no_space(&a.maintain_at(DAY).unwrap_err()));
    assert_eq!(ids(&d.0), keep);
    a.maintain_at(DAY + GRACE + 11).unwrap();
    assert!(a.pending.is_empty());
    assert_eq!(ids(&d.0), BTreeSet::from([100, 101]));
    assert_eq!(
        a.append_at(marker(102, true).as_bytes(), DAY + GRACE + 11)
            .unwrap(),
        Receipt::Stored
    );
    drop(a);
    assert!(opts().pending.is_empty());
}

#[test]
fn simulated_25_hours_retain_every_minute_in_the_last_day() {
    let d = Temp::new();
    let mut a = Archive::open_with(&d.0, 2 << 20, 40000, 2).unwrap();
    for minute in 0..=1500 {
        let now = minute * 60_000;
        a.maintain_at(now).unwrap();
        assert_eq!(
            a.append_at(marker(minute, false).as_bytes(), now).unwrap(),
            Receipt::Stored
        );
    }
    let current = ids(&d.0);
    assert_eq!(
        current.range(61..).copied().collect::<Vec<_>>(),
        (61..=1500).collect::<Vec<_>>()
    );
}

#[test]
fn archive_crash_child() {
    let Some(path) = std::env::var_os("PM_TEST_ARCHIVE_CRASH_CHILD") else {
        return;
    };
    let mut a = Archive::open_with(Path::new(&path), 65536, 600, 2).unwrap();
    if std::env::var_os("PM_TEST_ARCHIVE_REOPEN").is_some() {
        assert_eq!(ids(Path::new(&path)), BTreeSet::from([1, 2]));
        a.append_at(marker(3, false).as_bytes(), 3).unwrap();
        assert_eq!(ids(Path::new(&path)), BTreeSet::from([1, 2, 3]));
        return;
    }
    a.append_at(marker(1, false).as_bytes(), 1).unwrap();
    a.append_at(marker(2, false).as_bytes(), 2).unwrap();
    a.active.file.write_all(b"{\"incomplete\":").unwrap();
    a.active.file.sync_data().unwrap();
    println!("ARCHIVE_CHILD_READY");
    io::stdout().flush().unwrap();
    let mut byte = [0];
    io::stdin().read_exact(&mut byte).unwrap();
}
#[test]
fn killed_writer_reopens_complete_rows_without_overwrite() {
    let d = Temp::new();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "archive::tests::archive_crash_child",
            "--nocapture",
        ])
        .env("PM_TEST_ARCHIVE_CRASH_CHILD", &d.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(BufReader::new(child.stdout.take().unwrap())
        .lines()
        .any(|l| l.unwrap().contains("ARCHIVE_CHILD_READY")));
    assert!(Archive::open_with(&d.0, 65536, 600, 2).is_err());
    child.kill().unwrap();
    assert!(!child.wait().unwrap().success());
    let mut a = Archive::open_with(&d.0, 65536, 600, 2).unwrap();
    assert_eq!(ids(&d.0), BTreeSet::from([1, 2]));
    a.append_at(marker(3, false).as_bytes(), 3).unwrap();
    assert_eq!(ids(&d.0), BTreeSet::from([1, 2, 3]));
}
