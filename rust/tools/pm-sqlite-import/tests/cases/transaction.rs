use super::{invoke, isolated, snapshot, success};
use sqlx::PgPool;
use std::{path::Path, process::Output, time::Duration};

const HISTORICAL: &str = include_str!("../fixtures/historical.sql");

fn rejected(output: Output, reason: &str) {
    assert_eq!(output.status.code(), Some(1));
    assert!(
        output.stdout.is_empty(),
        "failed import emitted a success report"
    );
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(diagnostic.contains(reason), "{diagnostic}");
}

async fn sequence(db: &PgPool) -> (i64, bool) {
    sqlx::query_as("SELECT last_value,is_called FROM global_notices_id_seq")
        .fetch_one(db)
        .await
        .unwrap()
}

fn import_in_background(file: &Path, schema: &str) -> tokio::task::JoinHandle<Output> {
    let file = file.to_owned();
    let schema = schema.to_owned();
    tokio::task::spawn_blocking(move || invoke(&file, &schema, "--import"))
}

// Observe the actual importer waiting on our transaction; never rely on elapsed time
// to guess which of the two target-emptiness checks it has reached.
async fn wait_for_importer(db: &PgPool, blocker: i32, query_prefix: &str) {
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid))
                   AND starts_with(query,$2))",
            )
            .bind(blocker)
            .bind(query_prefix)
            .fetch_one(db)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("importer did not reach the expected PostgreSQL lock");
}

#[tokio::test]
async fn nonempty_preflight_rejects_before_taking_the_write_lock() {
    isolated(async |schema, pool| {
        let db = pool.pool();
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("history.db");
        snapshot(&file, HISTORICAL).await;
        let before = std::fs::read(&file).unwrap();
        sqlx::query("INSERT INTO runtime_settings VALUES ('existing','keep',19)")
            .execute(db)
            .await
            .unwrap();
        sqlx::query("SELECT setval('global_notices_id_seq',37,true)")
            .execute(db)
            .await
            .unwrap();
        let mut guard = db.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(schema)
            .execute(&mut *guard)
            .await
            .unwrap();
        // A missing early check would hit the importer's lock_timeout and report target busy.
        let dry = success(invoke(&file, schema, "--dry-run"));
        assert_eq!(dry["source"]["runtime_settings"][0], 1);
        rejected(invoke(&file, schema, "--import"), "non-empty target");
        guard.rollback().await.unwrap();
        let settings: Vec<(String, String, i64)> =
            sqlx::query_as("SELECT name,value,version FROM runtime_settings")
                .fetch_all(db)
                .await
                .unwrap();
        assert_eq!(settings, [("existing".to_owned(), "keep".to_owned(), 19)]);
        assert_eq!(sequence(db).await, (37, true));
        assert_eq!(std::fs::read(&file).unwrap(), before);
    })
    .await;
}

#[tokio::test]
async fn committed_writer_between_preflight_and_lock_is_preserved() {
    isolated(async |schema, pool| {
        let db = pool.pool();
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("history.db");
        snapshot(&file, HISTORICAL).await;
        let mut guard = db.begin().await.unwrap();
        let pid: i32 =
            sqlx::query_scalar("SELECT pg_backend_pid() FROM pg_advisory_xact_lock(hashtext($1))")
                .bind(schema)
                .fetch_one(&mut *guard)
                .await
                .unwrap();
        let importer = import_in_background(&file, schema);
        wait_for_importer(db, pid, "SELECT pg_advisory_xact_lock").await;
        sqlx::query("INSERT INTO proposal_attempts VALUES ('independent-writer', 1)")
            .execute(db)
            .await
            .unwrap();
        guard.commit().await.unwrap();
        rejected(importer.await.unwrap(), "non-empty target");
        let writers: Vec<String> = sqlx::query_scalar("SELECT member_key FROM proposal_attempts")
            .fetch_all(db)
            .await
            .unwrap();
        assert_eq!(writers, ["independent-writer"]);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM runtime_settings")
                .fetch_one(db)
                .await
                .unwrap(),
            0
        );
        assert_eq!(sequence(db).await, (1, false));
    })
    .await;
}

#[tokio::test]
async fn independent_writer_is_blocked_after_locked_recheck() {
    isolated(async |schema, pool| {
        let db = pool.pool();
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("history.db");
        snapshot(&file, HISTORICAL).await;
        let mut barrier = db.begin().await.unwrap();
        sqlx::query("ALTER SEQUENCE global_notices_id_seq CACHE 1")
            .execute(&mut *barrier)
            .await
            .unwrap();
        let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *barrier)
            .await
            .unwrap();
        let importer = import_in_background(&file, schema);
        wait_for_importer(db, pid, "ALTER SEQUENCE").await;
        let mut outsider = db.begin().await.unwrap();
        sqlx::query("SET LOCAL lock_timeout='150ms'")
            .execute(&mut *outsider)
            .await
            .unwrap();
        let err = sqlx::query("INSERT INTO proposal_attempts VALUES ('independent-writer', 1)")
            .execute(&mut *outsider)
            .await
            .unwrap_err();
        assert_eq!(
            err.as_database_error().unwrap().code().as_deref(),
            Some("55P03")
        );
        outsider.rollback().await.unwrap();
        barrier.rollback().await.unwrap();
        let report = success(importer.await.unwrap());
        assert_eq!(report["tables"]["proposal_attempts"]["rows"], 2);
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM proposal_attempts WHERE member_key='independent-writer'"
            )
            .fetch_one(db)
            .await
            .unwrap(),
            0
        );
    })
    .await;
}

#[tokio::test]
async fn verification_failure_rolls_back_then_retry_and_reverification_are_safe() {
    isolated(async |schema, pool| {
        let db = pool.pool();
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("history.db");
        snapshot(&file, HISTORICAL).await;
        let bytes = std::fs::read(&file).unwrap();
        sqlx::query("SELECT setval('global_notices_id_seq',37,true)")
            .execute(db)
            .await
            .unwrap();
        // Rewrite the copied data inside the import transaction, after staging. The
        // real digest check must catch it even though every insert succeeded.
        sqlx::query(
            "CREATE RULE corrupt_fixture AS ON INSERT TO runtime_settings DO ALSO
                     INSERT INTO proposal_attempts(member_key,created_at) VALUES ('extra',0)",
        )
        .execute(db)
        .await
        .unwrap();
        rejected(
            invoke(&file, schema, "--import"),
            "table verification failed",
        );
        assert_eq!(sequence(db).await, (37, true));
        let counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM runtime_settings),
            (SELECT count(*) FROM global_notices),(SELECT count(*) FROM proposal_attempts)",
        )
        .fetch_one(db)
        .await
        .unwrap();
        assert_eq!(counts, (0, 0, 0));
        sqlx::query("DROP RULE corrupt_fixture ON runtime_settings")
            .execute(db)
            .await
            .unwrap();
        let imported = success(invoke(&file, schema, "--import"));
        assert_eq!(imported["sequences"]["global_notices.id"], 56);
        let xmin = || {
            sqlx::query_scalar::<_, String>(
                "SELECT xmin::text FROM runtime_settings WHERE name='fixture'",
            )
            .fetch_one(db)
        };
        let initial_xmin = xmin().await.unwrap();
        rejected(invoke(&file, schema, "--import"), "non-empty target");
        for _ in 0..2 {
            let report = success(invoke(&file, schema, "--verify-only"));
            assert_eq!(report["tables"], imported["tables"]);
            assert_eq!(report["sequences"], imported["sequences"]);
        }
        assert_eq!(xmin().await.unwrap(), initial_xmin);
        assert_eq!(sequence(db).await, (56, false));
        sqlx::query("SELECT setval('global_notices_id_seq',100,true)")
            .execute(db)
            .await
            .unwrap();
        rejected(invoke(&file, schema, "--verify-only"), "sequence mismatch");
        assert_eq!(sequence(db).await, (100, true));
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
    })
    .await;
}

#[tokio::test]
async fn owner_history_is_preserved_with_and_without_source_owner_table() {
    for with_history in [false, true] {
        isolated(async move |schema, pool| {
            let tmp = tempfile::tempdir().unwrap();
            let file = tmp.path().join("owners.db");
            snapshot(&file, HISTORICAL).await;
            if with_history {
                snapshot(
                    &file,
                    "CREATE TABLE verifier_worker_owners(worker_id TEXT PRIMARY KEY,member_id TEXT,first_seen_at REAL);
                     INSERT INTO verifier_worker_owners VALUES ('active','original',1),('retired','historical',0)",
                ).await;
            }
            success(invoke(&file, schema, "--import"));
            let owners: Vec<(String, Option<String>, Option<f64>)> = sqlx::query_as(
                "SELECT worker_id,member_id,first_seen_at FROM verifier_worker_owners ORDER BY worker_id",
            ).fetch_all(pool.pool()).await.unwrap();
            let expected = if with_history {
                vec![
                    ("active".into(), Some("original".into()), Some(1.0)),
                    ("anonymous".into(), None, None),
                    ("retired".into(), Some("historical".into()), Some(0.0)),
                ]
            } else {
                vec![("active".into(), Some("current".into()), None), ("anonymous".into(), None, None)]
            };
            assert_eq!(owners, expected);
            success(invoke(&file, schema, "--verify-only"));
            sqlx::query("UPDATE verifier_worker_owners SET member_id='changed' WHERE worker_id='anonymous'")
                .execute(pool.pool()).await.unwrap();
            rejected(invoke(&file, schema, "--verify-only"), "table verification failed");
        }).await;
    }
}

#[tokio::test]
async fn capture_trigger_returns_to_its_original_mode() {
    for (mode, expected) in [
        ("DISABLE", "D"),
        ("ENABLE", "O"),
        ("ENABLE REPLICA", "R"),
        ("ENABLE ALWAYS", "A"),
    ] {
        isolated(async move |schema, pool| {
            let db = pool.pool();
            let tmp = tempfile::tempdir().unwrap();
            let file = tmp.path().join("verification.db");
            snapshot(
                &file,
                "CREATE TABLE verification_jobs(job_id TEXT,kind TEXT,backend TEXT,source TEXT,created_at REAL);
                 INSERT INTO verification_jobs VALUES ('fixture','L1','mock','synthetic',1)",
            ).await;
            let state = || sqlx::query_scalar::<_, String>(
                "SELECT tgenabled::text FROM pg_trigger WHERE tgrelid='verification_jobs'::regclass
                 AND tgname='capture_verification_event'",
            ).fetch_one(db);
            assert_eq!(state().await.unwrap(), "D");
            sqlx::query(&format!("ALTER TABLE verification_jobs {mode} TRIGGER capture_verification_event"))
                .execute(db).await.unwrap();
            assert_eq!(state().await.unwrap(), expected);
            let report = success(invoke(&file, schema, "--import"));
            assert_eq!(report["tables"]["verification_jobs"]["rows"], 1);
            assert_eq!(state().await.unwrap(), expected);
            success(invoke(&file, schema, "--verify-only"));
        }).await;
    }
}
