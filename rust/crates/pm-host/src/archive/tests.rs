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
fn exact_segment_and_volume_limits_survive_restart() {
    let d = Temp::new();
    let input = [1, 2, 3].map(|id| marker(id, false));
    let [first, second, third] = input.each_ref().map(|raw| {
        let row = Reader::default().read(raw.as_bytes(), Some(10)).unwrap();
        format!("{}\n", row.with_stored_ms(10).json_line())
    });
    let sealed = first + &second;
    let limit = sealed.len() as u64;
    let budget = SLOT as u64 + limit + third.len() as u64;
    let open = || Archive::open_with(&d.0, budget, limit, 1).unwrap();

    let mut a = open();
    for raw in &input[..2] {
        assert_eq!(a.append_at(raw.as_bytes(), 10).unwrap(), Receipt::Stored);
    }
    assert_eq!(
        fs::read_to_string(d.0.join(segment_name(1))).unwrap(),
        sealed
    );
    drop(a);

    let mut a = open();
    assert_eq!(
        a.append_at(input[2].as_bytes(), 10).unwrap(),
        Receipt::Stored
    );
    assert_eq!(a.sealed_bytes, limit);
    drop(a);

    let mut a = open();
    // A rejected append at the hour boundary must not rotate the active file.
    assert_eq!(
        a.append_at(marker(4, false).as_bytes(), HOUR).unwrap(),
        Receipt::Dropped
    );
    assert_eq!(a.sealed.len(), 1);
    assert_eq!(fs::read_to_string(&a.sealed[0].path).unwrap(), sealed);
    assert_eq!(
        fs::read_to_string(d.0.join(segment_name(2))).unwrap(),
        third
    );
}

#[test]
fn restart_between_seal_and_successor_preserves_hour_boundary() {
    let d = Temp::new();
    let open = || Archive::open_with(&d.0, 65536, 10000, 1).unwrap();
    let last = HOUR - 1;
    let mut a = open();
    a.append_at(marker(1, false).as_bytes(), last).unwrap();
    drop(a);

    // Model interruption after rename but before creation of the next active file.
    let sealed = d.0.join(format!("segment-{:020}-{last}-{last}.jsonl", 1));
    fs::rename(d.0.join(segment_name(1)), &sealed).unwrap();
    let original = fs::read(&sealed).unwrap();
    let mut a = open();
    let active = a.active.as_ref().unwrap();
    assert_eq!((active.seq, active.bytes), (2, 0));
    a.append_at(marker(2, false).as_bytes(), 0).unwrap();
    drop(a);

    let mut a = open();
    a.maintain_at(last).unwrap();
    assert_eq!(a.active.as_ref().unwrap().seq, 2);
    a.maintain_at(HOUR).unwrap();
    a.maintain_at(HOUR).unwrap();
    assert_eq!((a.sealed.len(), a.active.as_ref().unwrap().seq), (2, 3));
    a.append_at(marker(3, false).as_bytes(), HOUR).unwrap();
    assert_eq!(fs::read(&sealed).unwrap(), original);
    let records = rows(&d.0);
    assert_eq!(records.len(), 3);
    assert_eq!(ids(&d.0), BTreeSet::from([1, 2, 3]));
    assert_eq!(records[1]["stored_ms"], last);
    assert_eq!(records[2]["stored_ms"], HOUR);
}

#[test]
fn dropping_writer_releases_lock_even_with_a_duplicate_descriptor() {
    let d = Temp::new();
    let open = || Archive::open_with(&d.0, 65536, 10000, 2);
    let writer = open().unwrap();
    // Model the file description held by another thread's child between
    // fork and exec without relying on the process scheduler.
    let inherited = writer._lock.0.try_clone().unwrap();
    assert_eq!(open().err().unwrap().kind(), std::io::ErrorKind::WouldBlock);
    drop(writer);
    let replacement = open().unwrap();
    drop(inherited);
    assert_eq!(open().err().unwrap().kind(), std::io::ErrorKind::WouldBlock);
    drop(replacement);
    open().unwrap();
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
    assert!(d
        .0
        .join(segment_name(a.active.as_ref().unwrap().seq))
        .exists());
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
fn offline_archive_disk_budget_recovery() {
    let d = Temp::new();
    let start = 2 * DAY;
    let newest = start + 1;
    let later = start + HOUR;
    let expires = newest + DAY + GRACE;

    // Even marker IDs and equal-width timestamps keep normalized rows the same size.
    let row = Reader::default()
        .read(marker(2, false).as_bytes(), Some(start))
        .unwrap();
    let bytes = (row.with_stored_ms(start).json_line().len() + 1) as u64;
    let open = || Archive::open_with(&d.0, SLOT as u64 + 3 * bytes, 2 * bytes, 1).unwrap();
    let append = |a: &mut Archive, id, now| a.append_at(marker(id, false).as_bytes(), now).unwrap();
    let mut a = open();
    for (id, now) in [(2, start), (4, newest), (6, later)] {
        assert_eq!(append(&mut a, id, now), Receipt::Stored);
    }
    assert_eq!(append(&mut a, 8, later + 1), Receipt::Dropped);
    assert_eq!(a.drops, Some((later + 1, later + 1, 1)));

    // At expires - 1 the oldest row is eligible but its segment is still protected.
    for now in [newest + DAY, expires - 1] {
        a.maintain_at(now).unwrap();
        assert_eq!(ids(&d.0), BTreeSet::from([2, 4, 6]));
        assert!(a.warned);
    }
    assert_eq!(append(&mut a, 10, expires - 1), Receipt::Dropped);
    assert_eq!(a.drops, Some((later + 1, expires - 1, 2)));

    a.maintain_at(expires).unwrap();
    assert_eq!(ids(&d.0), BTreeSet::from([6]));
    assert_eq!(a.sealed_bytes, bytes);
    assert_eq!(a.drops, None);
    assert!(!a.warned);

    // Refill reclaimed space without increasing the budget or restarting the writer.
    assert_eq!(append(&mut a, 12, expires), Receipt::Stored);
    assert_eq!(append(&mut a, 14, expires + 1), Receipt::Stored);
    assert_eq!(append(&mut a, 16, expires + 2), Receipt::Dropped);
    assert_eq!(a.drops, Some((expires + 2, expires + 2, 1)));
    drop(a);

    let _reopened = open();
    assert_eq!(ids(&d.0), BTreeSet::from([6, 12, 14]));
    assert_eq!(rows(&d.0).len(), 3);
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
    a.active
        .as_mut()
        .unwrap()
        .file
        .write_all(b"{\"incomplete\":")
        .unwrap();
    a.active.as_mut().unwrap().file.sync_data().unwrap();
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

#[tokio::test]
async fn pg_event_outbox_recovery() {
    use pm_data::{apply_schema_migrations, load_schema_bundle, PgPoolConfig, PgPoolHandle};
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let schema = format!("pm_events_{}_{}", std::process::id(), now_ms().unwrap());
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    let result = tokio::task::LocalSet::new()
        .run_until(async {
            tokio::task::spawn_local(async move {
                apply_schema_migrations(&pool, &load_schema_bundle().unwrap(), 1.)
                    .await
                    .unwrap();
                exercise_event_delivery(&pool).await;
                exercise_replay(&pool).await;
                exercise_results(&pool).await;
                pool.close().await;
            })
            .await
        })
        .await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    result.unwrap();
}

async fn exercise_event_delivery(pool: &pm_data::PgPoolHandle) {
    use delivery::drain_batch;
    use pm_data::event_outbox::Delivery;
    use std::sync::{Arc, Mutex};
    let db = pool.pool();
    let insert="INSERT INTO verification_jobs(job_id,task_id,kind,backend,source,created_at) VALUES ($1,'private-task','L1','mock','private-body',1)";
    sqlx::query(insert)
        .bind("inactive")
        .execute(db)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE verification_jobs ENABLE TRIGGER capture_verification_event")
        .execute(db)
        .await
        .unwrap();
    let mut tx = db.begin().await.unwrap();
    sqlx::query(insert)
        .bind("rollback")
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(Delivery::claim(pool, 64).await.unwrap().is_empty());
    tx.rollback().await.unwrap();
    sqlx::query(insert)
        .bind("private-job")
        .execute(db)
        .await
        .unwrap();
    sqlx::query("UPDATE verification_jobs SET status='CLAIMED',lease_epoch=1,worker_id='private-worker' WHERE job_id='private-job'").execute(db).await.unwrap();
    sqlx::query("UPDATE verification_jobs SET status=status WHERE job_id='private-job'")
        .execute(db)
        .await
        .unwrap();
    let serialized: Vec<String> =
        sqlx::query_scalar("SELECT row_to_json(e)::text FROM node_event_outbox e")
            .fetch_all(db)
            .await
            .unwrap();
    assert_eq!(serialized.len(), 2);
    assert!(!serialized.iter().any(|line| line.contains("private-")));
    let (a, b) = tokio::join!(Delivery::claim(pool, 64), Delivery::claim(pool, 64));
    let mut claimed = a.unwrap();
    claimed.extend(b.unwrap());
    assert_eq!(claimed.len(), 1);
    let first = claimed.pop().unwrap();
    assert_eq!(first.job_seq, 1);
    let expire = "UPDATE node_event_outbox SET available_at=clock_timestamp() WHERE job_seq=1";
    sqlx::query(expire).execute(db).await.unwrap();
    let second = Delivery::claim(pool, 1).await.unwrap().pop().unwrap();
    assert!(!first.acknowledge(pool).await.unwrap());
    let dir = Temp::new();
    let open = || Archive::open(&dir.0, DEFAULT_BUDGET).unwrap();
    let line = second.record.as_ref().unwrap().json_line();
    assert_eq!(open().append(line.as_bytes()).unwrap(), Receipt::Stored);
    // Lost acknowledgement. Reopen the archive after the SQL lease expires.
    sqlx::query(expire).execute(db).await.unwrap();
    let archive = Arc::new(Mutex::new(open()));
    for expected in [1, 1, 0] {
        assert_eq!(
            drain_batch(pool, archive.clone(), 64).await.unwrap(),
            expected
        );
    }
    let events = rows(&dir.0);
    assert_eq!(events.len(), 3);
    assert_eq!(events[0]["event_id"], events[1]["event_id"]);
    assert_ne!(events[1]["event_id"], events[2]["event_id"]);
    assert_eq!(events[2]["detail"]["state"], "CLAIMED");
    assert_eq!(events[2]["detail"]["lease_epoch"], 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(archived_at) FROM node_event_outbox")
            .fetch_one(db)
            .await
            .unwrap(),
        2
    );

    // Exhaust ordinary space and both durable reserve slots, then grow the budget.
    let small = Temp::new();
    let mut writer = Archive::open_with(&small.0, 4096 + 2400, 800, 2).unwrap();
    while writer.append(marker(1, false).as_bytes()).unwrap() == Receipt::Stored {}
    for id in 2..=3 {
        assert_eq!(
            writer.append(marker(id, true).as_bytes()).unwrap(),
            Receipt::Reserved
        );
    }
    sqlx::query(insert)
        .bind("blocked")
        .execute(db)
        .await
        .unwrap();
    let full = Arc::new(Mutex::new(writer));
    for _ in 0..8 {
        assert_eq!(drain_batch(pool, full.clone(), 64).await.unwrap(), 0);
        sqlx::query(
            "UPDATE node_event_outbox SET available_at=clock_timestamp() WHERE archived_at IS NULL",
        )
        .execute(db)
        .await
        .unwrap();
    }
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT isolated_reason FROM node_event_outbox WHERE archived_at IS NULL"
        )
        .fetch_one(db)
        .await
        .unwrap(),
        "archive_io"
    );
    assert!(Delivery::claim(pool, 1).await.unwrap().is_empty());
    drop(full);
    let mut writer = Archive::open_with(&small.0, 65536, 800, 2).unwrap();
    writer.maintain().unwrap();
    sqlx::query("UPDATE node_event_outbox SET failures=0,isolated_reason=NULL WHERE isolated_reason='archive_io'").execute(db).await.unwrap();
    assert_eq!(
        drain_batch(pool, Arc::new(Mutex::new(writer)), 64)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM node_event_outbox WHERE archived_at IS NULL"
        )
        .fetch_one(db)
        .await
        .unwrap(),
        0
    );
}

async fn exercise_replay(pool: &pm_data::PgPoolHandle) {
    use pm_data::event_outbox::{Replay, ReplayRange};
    use std::os::unix::fs::PermissionsExt;
    let db = pool.pool();
    sqlx::query("INSERT INTO verification_jobs(job_id,task_id,kind,backend,source,created_at)
        SELECT 'batch-'||n,'synthetic-task','L1','mock','synthetic-body',1 FROM generate_series(1,257) n").execute(db).await.unwrap();
    let all = ReplayRange::Cursor(0, i64::MAX);
    let mut snapshot = Replay::open(pool, all).await.unwrap();
    let first = snapshot.next_page().await.unwrap();
    assert_eq!(first.len(), 256);
    sqlx::query(
        "INSERT INTO verification_jobs(job_id,task_id,kind,backend,source,created_at)
        VALUES('late','synthetic-task','L1','mock','synthetic-body',1)",
    )
    .execute(db)
    .await
    .unwrap();
    assert_eq!(snapshot.next_page().await.unwrap().len(), 4);
    assert!(snapshot.next_page().await.unwrap().is_empty());
    snapshot.close().await.unwrap();
    let query = "SELECT row_to_json(e)::text FROM node_event_outbox e ORDER BY cursor_id";
    let before: Vec<String> = sqlx::query_scalar(query).fetch_all(db).await.unwrap();
    let tmp = Temp::new();
    let out = tmp.0.join("cursor");
    let cursor = first[0].0;
    let one = ReplayRange::Cursor(cursor, cursor + 1);
    assert_eq!(replay::export(pool, one, &out).await.unwrap(), 1);
    assert_eq!(
        fs::metadata(&out).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        replay::export(pool, all, &out).await.unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(rows(&out), vec![first[0].1.fields().clone()]);
    let ms = first[0].1.fields()["source_ms"].as_i64().unwrap();
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM node_event_outbox WHERE source_ms=$1")
            .bind(ms)
            .fetch_one(db)
            .await
            .unwrap();
    let timed = tmp.0.join("time");
    assert_eq!(
        replay::export(pool, ReplayRange::SourceMs(ms, ms + 1), &timed)
            .await
            .unwrap(),
        count as u64
    );
    assert!(rows(&timed)
        .iter()
        .all(|r| r["source_ms"] == ms && r["stored_ms"].is_null()));
    let invalid = tmp.0.join("invalid");
    assert!(replay::export(pool, ReplayRange::Cursor(4, 4), &invalid)
        .await
        .is_err());
    assert!(!invalid.exists());
    let full = tmp.0.join("full");
    assert_eq!(replay::export(pool, all, &full).await.unwrap(), 261);
    let after: Vec<String> = sqlx::query_scalar(query).fetch_all(db).await.unwrap();
    assert_eq!(before, after);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires rootless Podman and an already installed compatible image"]
fn offline_container_recovery() {
    use std::{sync::mpsc, thread, time::Duration};
    struct Container(PathBuf);
    impl Container {
        fn id(&self) -> Option<String> {
            let id = fs::read_to_string(&self.0).ok()?.trim().to_owned();
            (id.len() == 64 && id.bytes().all(|c| c.is_ascii_hexdigit())).then_some(id)
        }
    }
    impl Drop for Container {
        fn drop(&mut self) {
            if let Some(id) = self.id() {
                let _ = Command::new("podman")
                    .args(["rm", "--force", "--ignore", &id])
                    .status();
            }
        }
    }
    let work = Temp::new();
    let fixture = work.0.join("fixture");
    let volume = work.0.join("volume");
    DirBuilder::new().mode(0o700).create(&volume).unwrap();
    fs::copy(std::env::current_exe().unwrap(), &fixture).unwrap();
    let image = std::env::var("PM_ARCHIVE_TEST_IMAGE")
        .unwrap_or_else(|_| "docker.io/library/debian:trixie".into());
    assert!(!image.is_empty() && !image.starts_with('-'));
    let run = |reopen: bool, container: &Container| {
        let mut cmd = Command::new("podman");
        cmd.args([
            "run",
            "--network=none",
            "--read-only",
            "--pull=never",
            "--cidfile",
        ])
        .arg(&container.0)
        .arg("-v")
        .arg(format!("{}:/fixture:ro,Z", fixture.display()))
        .arg("-v")
        .arg(format!("{}:/archive:Z", volume.display()))
        .args([
            "-e",
            "PM_TEST_ARCHIVE_CRASH_CHILD=/archive",
            "--entrypoint=/fixture",
        ]);
        if reopen {
            cmd.args(["-e", "PM_TEST_ARCHIVE_REOPEN=1"]);
        } else {
            cmd.arg("-i").stdin(Stdio::piped());
        }
        cmd.arg(&image).args([
            "--exact",
            "archive::tests::archive_crash_child",
            "--nocapture",
        ]);
        cmd
    };
    let writer = Container(work.0.join("writer.cid"));
    let mut child = run(false, &writer).stdout(Stdio::piped()).spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.contains("ARCHIVE_CHILD_READY") {
                let _ = tx.send(());
            }
        }
    });
    rx.recv_timeout(Duration::from_secs(30))
        .expect("missing durable-write barrier");
    assert!(Command::new("podman")
        .args(["kill", "--signal", "KILL", &writer.id().unwrap()])
        .status()
        .unwrap()
        .success());
    assert_eq!(child.wait().unwrap().code(), Some(137));
    reader.join().unwrap();
    let reopened = Container(work.0.join("reopen.cid"));
    assert!(run(true, &reopened).status().unwrap().success());
    assert_eq!(ids(&volume), BTreeSet::from([1, 2, 3]));
}

async fn exercise_results(pool: &pm_data::PgPoolHandle) {
    use pm_data::event_outbox::{Replay, ReplayRange};
    let db = pool.pool();
    let start: i64 = sqlx::query_scalar("SELECT max(cursor_id)+1 FROM node_event_outbox")
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM pg_trigger WHERE tgname IN ('capture_terminal_job','capture_verification_result') AND tgrelid IN ('verification_jobs'::regclass,'verifications'::regclass) AND tgenabled='D'").fetch_one(db).await.unwrap(),2);
    sqlx::raw_sql("ALTER TABLE verification_jobs ENABLE TRIGGER capture_terminal_job;
        ALTER TABLE verifications ENABLE TRIGGER capture_verification_result;
        INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend) VALUES('private-task','Demo','fixture','[]','lean');
        INSERT INTO nodes(node_id,task_id,statement,imports) VALUES('private-node','private-task','fixture','[]');").execute(db).await.unwrap();
    let finish="UPDATE verification_jobs SET status='DONE',source='',result_json='private-result' WHERE job_id='private-job'";
    let verify="INSERT INTO verifications(node_id,lease_epoch,tier,backend,ok,guard_ok,duration_ms,lean_error_digest,verifiable_fact,compiler_checked,counts_toward_job_outcome)
        VALUES('private-node',1,'L1','lean',$1,1,1,'private-error','private-fact',$2,$3)";
    let mut tx = db.begin().await.unwrap();
    sqlx::query(finish).execute(&mut *tx).await.unwrap();
    sqlx::query(verify)
        .bind(1)
        .bind(1)
        .bind(1)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    for _ in 0..2 {
        sqlx::query(finish).execute(db).await.unwrap();
    }
    for (ok, checked, counts) in [(1, 0, 1), (0, 1, 0), (0, 1, 1), (1, 1, 1)] {
        sqlx::query(verify)
            .bind(ok)
            .bind(checked)
            .bind(counts)
            .execute(db)
            .await
            .unwrap();
    }
    let mut replay = Replay::open(pool, ReplayRange::Cursor(start, i64::MAX))
        .await
        .unwrap();
    let page = replay.next_page().await.unwrap();
    replay.close().await.unwrap();
    assert_eq!(page.len(), 5);
    let states = [
        "DONE",
        "INCONCLUSIVE",
        "INCONCLUSIVE",
        "REJECTED",
        "VERIFIED",
    ];
    for ((_, row), state) in page.iter().zip(states) {
        let data = row.fields();
        assert_eq!(data["detail"]["state"], state);
        assert!(!row.json_line().contains("private-"));
        assert_eq!(
            data["stage"],
            if state == "DONE" {
                "job.completed"
            } else {
                "verification.result"
            }
        );
        assert_eq!(data.get("node_id").is_some(), state != "DONE");
        assert_eq!(data.get("job_id").is_some(), state == "DONE");
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT job_seq FROM node_event_outbox WHERE state='DONE'")
            .fetch_one(db)
            .await
            .unwrap(),
        3
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT job_seq FROM node_event_outbox WHERE state='VERIFIED'"
        )
        .fetch_one(db)
        .await
        .unwrap(),
        4
    );

    let start: i64 = sqlx::query_scalar("SELECT max(cursor_id)+1 FROM node_event_outbox")
        .fetch_one(db)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE runtime_settings ENABLE TRIGGER capture_gateway_receipt")
        .execute(db)
        .await
        .unwrap();
    let save =
        "INSERT INTO runtime_settings(name,value,version) VALUES('goldbach_gateway_jobs',$1,1)
        ON CONFLICT(name) DO UPDATE SET value=EXCLUDED.value,version=runtime_settings.version+1";
    let mut tx = db.begin().await.unwrap();
    sqlx::query(save)
        .bind(
            json!({"jobs":{"rolled-back":{"state":"accepted","submission_id":"never"}}})
                .to_string(),
        )
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    for value in [
        r#"{"jobs":[]}"#,
        r#"{"jobs":null}"#,
        "legacy-invalid",
        r#"{"jobs":{" ":{"state":"accepted","submission_id":"x"},"missing":{"state":"accepted"},"blank":{"state":"accepted","submission_id":" "},"no-state":{"submission_id":"x"},"bad":{"state":"accepted","submission_id":{}}}}"#,
    ] {
        sqlx::query(save).bind(value).execute(db).await.unwrap();
    }
    for state in [
        "checking",
        "kernel_verified",
        "accepted",
        "accepted",
        "checking",
        "accepted",
    ] {
        let body = json!({"jobs":{"private-task":{"state":state,"submission_id":"private-submission","outbox_key":"private-key","diagnostic":"private-body"}}});
        sqlx::query(save)
            .bind(body.to_string())
            .execute(db)
            .await
            .unwrap();
    }
    let mut replay = Replay::open(pool, ReplayRange::Cursor(start, i64::MAX))
        .await
        .unwrap();
    let page = replay.next_page().await.unwrap();
    replay.close().await.unwrap();
    assert_eq!(page.len(), 1);
    let row = &page[0].1;
    assert_eq!(row.fields()["stage"], "gateway.receipt");
    assert_eq!(row.fields()["service"], "goldbach-gateway");
    assert_eq!(row.fields()["detail"], json!({"state":"ACCEPTED"}));
    assert!(row.fields()["outbox_key"].is_string() && row.fields()["submission_id"].is_string());
    assert!(row.fields().get("job_id").is_none());
    assert!(!row.json_line().contains("private-"));
    let next = json!({"jobs":{
        "private-task":{"state":"accepted","submission_id":"private-second"},
        "private-other":{"state":"accepted","submission_id":"private-submission"}
    }});
    sqlx::query(save)
        .bind(next.to_string())
        .execute(db)
        .await
        .unwrap();
    let sequences: Vec<i64> = sqlx::query_scalar(
        "SELECT job_seq FROM node_event_outbox WHERE state='ACCEPTED' ORDER BY job_seq",
    )
    .fetch_all(db)
    .await
    .unwrap();
    assert_eq!(sequences, [1, 1, 2]);

    // Compare every pending row (including the pagination fixture) with the
    // durable archive. Previously acknowledged rows belong to earlier volumes.
    use std::{
        collections::BTreeSet,
        sync::{Arc, Mutex},
    };
    let pending: i64 = sqlx::query_scalar(
        "SELECT min(cursor_id) FROM node_event_outbox WHERE archived_at IS NULL",
    )
    .fetch_one(db)
    .await
    .unwrap();
    let mut replay = Replay::open(pool, ReplayRange::Cursor(pending, i64::MAX))
        .await
        .unwrap();
    let mut expected = BTreeSet::new();
    loop {
        let page = replay.next_page().await.unwrap();
        if page.is_empty() {
            break;
        }
        for (_, row) in page {
            assert!(expected.insert(row.fields()["event_id"].as_str().unwrap().to_owned()));
        }
    }
    replay.close().await.unwrap();
    assert_eq!(expected.len(), 258 + 5 + 3);
    let dir = Temp::new();
    let archive = Arc::new(Mutex::new(Archive::open(&dir.0, DEFAULT_BUDGET).unwrap()));
    while delivery::drain_batch(pool, archive.clone(), 32)
        .await
        .unwrap()
        > 0
    {}
    drop(archive);
    let stored = rows(&dir.0);
    assert_eq!(stored.len(), expected.len());
    for row in stored {
        assert!(expected.remove(row["event_id"].as_str().unwrap()));
    }
    assert!(expected.is_empty());
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM node_event_outbox WHERE archived_at IS NULL"
        )
        .fetch_one(db)
        .await
        .unwrap(),
        0
    );
}

#[test]
fn trailing_slash_symlink_is_rejected_and_reserve_drains_fifo_in_one_segment() {
    use std::os::unix::fs::symlink;
    let target = Temp::new();
    let link_parent = Temp::new();
    let link = link_parent.0.join("alias");
    symlink(&target.0, &link).unwrap();
    let with_slash = PathBuf::from(format!("{}/", link.display()));
    assert!(Archive::open(&with_slash, DEFAULT_BUDGET).is_err());

    let d = Temp::new();
    let opts = || Archive::open_with(&d.0, 4096 + 4000, 2000, 2).unwrap();
    let mut a = opts();
    let mut next = 1;
    while a.append_at(marker(next, false).as_bytes(), 10).unwrap() == Receipt::Stored {
        next += 1;
    }
    assert_eq!(
        a.append_at(marker(100, true).as_bytes(), 20).unwrap(),
        Receipt::Reserved
    );
    assert_eq!(
        a.append_at(marker(101, true).as_bytes(), 21).unwrap(),
        Receipt::Reserved
    );
    drop(a);
    let mut a = opts();
    assert!(no_space(&a.maintain_at(DAY).unwrap_err()));
    a.maintain_at(DAY + GRACE + 11).unwrap();
    // Both reserved events from the same hour drain into ONE sealed segment in FIFO order.
    assert_eq!(a.sealed.len(), 1);
    let drained: Vec<u64> = rows(&d.0)
        .into_iter()
        .map(|row| u64::from_str_radix(row["event_id"].as_str().unwrap(), 16).unwrap())
        .collect();
    assert_eq!(drained, vec![100, 101]);
}
