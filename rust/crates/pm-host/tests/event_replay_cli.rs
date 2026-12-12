//! Exercise the Unix replay entrypoint against a disposable PostgreSQL schema.
#![cfg(unix)]

use std::{
    env, fs,
    ops::Range,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{SystemTime, UNIX_EPOCH},
};

use pm_data::{apply_schema_migrations, load_schema_bundle, PgPoolConfig, PgPoolHandle};
use pm_domain::event_stream::{event_id, EVENT_SCHEMA};
use serde_json::{json, Value};
use tokio::task::LocalSet;

fn host_command() -> Command {
    let binary = std::env::var_os("PM_NATIVE_TEST_DIR")
        .map(|dir| Path::new(&dir).join("host-cli"))
        .unwrap_or_else(|| Path::new(env!("CARGO_BIN_EXE_pm-host")).to_owned());
    Command::new(binary)
}

const BASE_MS: i64 = 1_790_000_000_000;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).expect("remove replay test directory");
    }
}

#[tokio::test]
async fn replay_events_cli_exports_read_only_half_open_windows() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
        );
        eprintln!("Skipping event replay CLI test (PROOFMESH_DATABASE_URL unset)");
        return;
    };
    let schema = format!(
        "pm_replay_cli_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let root = env::temp_dir().join(&schema);
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let root = TempDir(root);
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();

    // Keep assertion failures in the task until the schema has been dropped.
    let local = LocalSet::new();
    let task = local.spawn_local(exercise_replay(dsn, schema.clone(), root.0.clone()));
    let result = local.run_until(task).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

async fn exercise_replay(dsn: String, schema: String, root: PathBuf) {
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    apply_schema_migrations(&pool, &load_schema_bundle().unwrap(), 1.0)
        .await
        .unwrap();
    // Reverse source time relative to cursor order. Both windows cross a 256-row
    // page and include archived, isolated and ready-to-deliver events.
    sqlx::query(
        "INSERT INTO node_event_outbox
            (cursor_id, producer_key, job_hash, job_seq, task_hash, lease_epoch, state,
             source_ms, archived_at, isolated_reason, failures, generation)
         SELECT n, ('00000000-0000-4000-8000-' || lpad(n::text, 12, '0'))::uuid,
                lpad(n::text, 64, '0'), 1, repeat('a', 64), 0, 'QUEUED', $1::bigint - n,
                CASE WHEN n = 3 THEN clock_timestamp() END,
                CASE WHEN n = 4 THEN 'archive_io' END,
                CASE WHEN n = 4 THEN 8 ELSE 0 END, n
         FROM generate_series(1, 260) AS n",
    )
    .bind(BASE_MS)
    .execute(pool.pool())
    .await
    .unwrap();
    let snapshot = || {
        sqlx::query_scalar::<_, String>(
            "SELECT row_to_json(o)::text FROM node_event_outbox o ORDER BY cursor_id",
        )
        .fetch_all(pool.pool())
    };
    let before = snapshot().await.unwrap();
    let replay = |kind: &str, start: i64, end: i64, dir: &Path| {
        host_command()
            .env_clear()
            .env("PROOFMESH_DATABASE_URL", &dsn)
            .env("PROOFMESH_RUST_PG_SCHEMA", &schema)
            .args(["--replay-events", kind])
            .arg(start.to_string())
            .arg(end.to_string())
            .arg(dir)
            .output()
            .expect("run pm-host --replay-events")
    };
    let cursor_dir = root.join("cursor");
    let time_dir = root.join("time");
    let cursor = replay("cursor", 2, 259, &cursor_dir);
    let original = assert_export(cursor, &cursor_dir, 2..259);
    let timed = replay("source-ms", BASE_MS - 259, BASE_MS - 2, &time_dir);
    assert_export(timed, &time_dir, 3..260);

    let invalid = root.join("invalid-window");
    for (kind, start, end) in [("cursor", 2, 2), ("source-ms", BASE_MS, BASE_MS - 1)] {
        let refused = replay(kind, start, end, &invalid);
        assert_eq!(refused.status.code(), Some(1), "{kind} {start}..{end}");
        assert!(refused.stdout.is_empty());
        assert!(!invalid.exists(), "invalid window created output");
    }

    // Use a different window so an existing segment name cannot mask directory reuse.
    let empty = root.join("existing-directory");
    fs::create_dir(&empty).unwrap();
    let occupied = root.join("existing-file");
    fs::write(&occupied, b"keep").unwrap();
    for path in [&cursor_dir, &empty, &occupied] {
        let refused = replay("cursor", 1, 3, path);
        assert_eq!(refused.status.code(), Some(1), "existing path {path:?}");
        assert!(refused.stdout.is_empty());
        let error = String::from_utf8_lossy(&refused.stderr);
        assert!(error.contains("AlreadyExists"), "unexpected error {error}");
    }
    assert!(
        segment(&cursor_dir, 2..259) == original,
        "original export changed"
    );
    assert_eq!(fs::read_dir(&empty).unwrap().count(), 0);
    assert_eq!(fs::read(&occupied).unwrap(), b"keep");
    assert!(
        snapshot().await.unwrap() == before,
        "replay changed the outbox"
    );

    // Make the transaction mode observable from the child, even if a writable
    // transaction would have happened to leave the outbox untouched.
    sqlx::raw_sql(&format!(
        "ALTER TABLE {schema}.node_event_outbox RENAME TO replay_source;
         CREATE VIEW {schema}.node_event_outbox AS SELECT * FROM {schema}.replay_source
         WHERE current_setting('transaction_read_only') = 'on'
           AND current_setting('transaction_isolation') = 'repeatable read'"
    ))
    .execute(pool.pool())
    .await
    .unwrap();
    let repeat_dir = root.join("repeat");
    let repeat = replay("cursor", 2, 259, &repeat_dir);
    let repeated = assert_export(repeat, &repeat_dir, 2..259);
    assert!(repeated == original, "repeat export changed");
    pool.close().await;
}

fn segment(dir: &Path, cursors: Range<i64>) -> String {
    assert_eq!(
        fs::metadata(dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::read_dir(dir).unwrap().count(),
        1,
        "expected one sealed segment"
    );
    let min = BASE_MS - (cursors.end - 1);
    let max = BASE_MS - cursors.start;
    let path = dir.join(format!("segment-{:020}-{min}-{max}.jsonl", 1));
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fs::read_to_string(path).unwrap()
}

fn assert_export(output: Output, dir: &Path, cursors: Range<i64>) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("exported {} events\n", cursors.end - cursors.start)
    );
    let contents = segment(dir, cursors.clone());
    assert!(contents.ends_with('\n'));
    let mut lines = contents.lines();
    for cursor in cursors {
        let row: Value = serde_json::from_str(lines.next().expect("missing event")).unwrap();
        let key = format!("00000000-0000-4000-8000-{cursor:012}");
        assert_eq!(
            row,
            json!({
                "schema": EVENT_SCHEMA, "stream": "state", "service": "pm-host",
                "stage": "job.queued", "event_id": event_id("pm-host", &key),
                "job_id": format!("{cursor:064}"), "task_id": "a".repeat(64),
                "source_ms": BASE_MS - cursor, "stored_ms": null,
                "detail": {"state": "QUEUED", "lease_epoch": 0}
            }),
            "cursor {cursor}"
        );
    }
    assert!(lines.next().is_none(), "unexpected extra event");
    contents
}
