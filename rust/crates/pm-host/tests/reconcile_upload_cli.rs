//! Exercise the real upload recovery entrypoint with synthetic evidence on stdin.
#[path = "support/goldbach.rs"]
mod goldbach;

use std::{
    env,
    io::Write,
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

use pm_data::{apply_schema_migrations, load_schema_bundle, PgPoolConfig, PgPoolHandle};
use serde_json::{json, Value};
use tokio::task::LocalSet;

fn host_command() -> Command {
    Command::new(goldbach::staged_path(
        "host-cli",
        env!("CARGO_BIN_EXE_pm-host"),
    ))
}

const KEY: &str = "submit:L-demo:5bd862ab97cb0133363a7c0568b26606";
const UUID: &str = "07a90a3e-3e70-5bd5-b07f-8d821156c153";
const CANARY: &str = "synthetic-private-marker";
const USAGE: &str = "usage: pm-host --reconcile-upload [--apply] < evidence.json";
const INVALID: &str = "unable to reconcile upload; check evidence and database state";
const REVIEW: &str = "manual review required";

fn run_cli(
    config: Option<&PgPoolConfig>,
    apply: bool,
    input: &str,
    stdout: &str,
    error: Option<&str>,
) {
    let mut command = host_command();
    command.env_clear();
    // Windows: getaddrinfo needs the OS env (SYSTEMROOT) to resolve hosts;
    // env_clear() strips it and the child then fails name resolution.
    // Re-add only the non-secret OS variable so the no-credential intent holds.
    #[cfg(windows)]
    if let Some(sysroot) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", sysroot);
    }
    command.arg("--reconcile-upload");
    if apply {
        command.arg("--apply");
    }
    if let Some(config) = config {
        command
            .env("PROOFMESH_DATABASE_URL", &config.dsn)
            .env("PROOFMESH_RUST_PG_SCHEMA", config.schema.as_ref().unwrap());
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("launch pm-host --reconcile-upload");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();

    // Allow only public output. Never copy unexpected child output into test logs.
    let stderr = error
        .map(|message| format!("Error: {message:?}\n"))
        .unwrap_or_default();
    assert!(
        output.stdout == stdout.as_bytes(),
        "expected only {stdout:?} on stdout"
    );
    assert!(
        output.stderr == stderr.as_bytes(),
        "expected only {stderr:?} on stderr"
    );
    assert_eq!(output.status.code(), Some(i32::from(error.is_some())));
}

#[test]
fn invalid_stdin_is_rejected_before_database_configuration() {
    let malformed = format!(r#"{{"key":"{KEY}","token":"{CANARY}""#);
    run_cli(None, true, &malformed, "", Some("invalid evidence JSON"));
    let unpaired = json!({"key": KEY, "status": {"diagnostic": CANARY}});
    run_cli(None, true, &unpaired.to_string(), "", Some(USAGE));
    let mut large = json!({"key": KEY}).to_string();
    large.push_str(&" ".repeat(1024 * 1024 + 1 - large.len()));
    run_cli(None, false, &large, "", Some("evidence exceeds 1 MiB"));
}

#[tokio::test]
async fn reconcile_upload_previews_then_records_once_across_processes() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
        );
        eprintln!("Skipping upload reconciliation (PROOFMESH_DATABASE_URL unset)");
        return;
    };
    let schema = format!(
        "pm_reconcile_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();

    // Propagate assertion failures only after dropping this test's schema.
    let config = PgPoolConfig::new(dsn).with_schema(&schema);
    let local = LocalSet::new();
    let task = local.spawn_local(exercise(config));
    let result = local.run_until(task).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

async fn seed(db: &sqlx::PgPool, state: &str) {
    let jobs = json!({"jobs": {
        "L-demo": {
            "state":"submitting", "account":"Team", "head":"b".repeat(40),
            "version":4, "outbox_key":KEY, "outbox_uuid":UUID, "updated":1.0,
            "submission_id":"", "previous_id":"old", "submit_format":"source", "failures":2
        },
        "other":{"untouched":true}
    }});
    let (state, jobs) = if matches!(state, "BLOCKED_UPLOAD" | "BLOCKED_SAVED" | "BLOCKED_CLAIM") {
        let mut jobs = jobs;
        let job = &mut jobs["jobs"]["L-demo"];
        job["state"] = json!("blocked");
        job["resume_state"] = json!(if state == "BLOCKED_CLAIM" {
            "claiming"
        } else {
            "submitting"
        });
        (
            if state == "BLOCKED_SAVED" {
                "REMOTE_ACCEPTED"
            } else {
                "FAILED_TERMINAL"
            },
            jobs,
        )
    } else {
        (state, jobs)
    };
    let receipt = if state == "REMOTE_ACCEPTED" {
        "synthetic-receipt"
    } else {
        ""
    };
    let outbox = json!({
        "schema_version":1, "stats":{"reconciled":3, "reconciled_from_recovery":1},
        "entries":{(KEY):{
            "action":"submit", "idempotency_key":KEY, "artifact_sha256":"a".repeat(64),
            "task_id":"L-demo", "submission_uuid":UUID, "updated_at":2.0,
            "state":state, "attempts":1, "remote_ref":receipt, "history":[],
            "payload":{"version":4, "head":"b".repeat(40), "submit_format":"source"}
        }}
    });
    sqlx::query(
        "INSERT INTO runtime_settings(name,value,version)
         VALUES ('goldbach_gateway_jobs',$1,1), ('goldbach_outbox',$2,1)
         ON CONFLICT (name) DO UPDATE SET value=EXCLUDED.value,version=runtime_settings.version+1",
    )
    .bind(jobs.to_string())
    .bind(outbox.to_string())
    .execute(db)
    .await
    .unwrap();
}

async fn exercise(config: PgPoolConfig) {
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    apply_schema_migrations(&pool, &load_schema_bundle().unwrap(), 1.0)
        .await
        .unwrap();
    let db = pool.pool();
    let snapshot = || {
        sqlx::query_as::<_, (String, i64)>(
            "SELECT value,version FROM runtime_settings
             WHERE name IN ('goldbach_gateway_jobs','goldbach_outbox') ORDER BY name",
        )
        .fetch_all(db)
    };
    let run = |apply, input: &Value, stdout: &str, error: Option<&str>| {
        run_cli(Some(&config), apply, &input.to_string(), stdout, error)
    };
    let key_only = json!({"key":KEY});
    let evidence = json!({
        "key":KEY,
        "status":{"gap":"L-demo", "kind":"prove", "handle":"team", "state":"accepted",
                  "submission_id":"synthetic-receipt", "diagnostic":CANARY},
        "requested":{"head":"b".repeat(40), "uploaded":true,
                     "submission_id":"synthetic-receipt", "token":CANARY}
    });
    let missing = json!({"key":"submit:missing"});
    let mut wrong = evidence.clone();
    wrong["status"]["handle"] = json!("wrong-account");
    let mut unknown = evidence.clone();
    unknown["status"]["state"] = json!("unknown");
    let mut mismatch = evidence.clone();
    mismatch["requested"]["submission_id"] = json!("different-receipt");

    for (state, input, stdout, error) in [
        ("UNKNOWN", &key_only, "", INVALID),
        ("DISPATCHING", &missing, "", INVALID),
        ("DISPATCHING", &wrong, "", INVALID),
        ("DISPATCHING", &key_only, "unconfirmed\n", REVIEW),
        ("DISPATCHING", &unknown, "unconfirmed\n", REVIEW),
        ("FAILED_RETRYABLE", &mismatch, "unconfirmed\n", REVIEW),
        ("FAILED_TERMINAL", &evidence, "dead_letter\n", REVIEW),
        ("BLOCKED_UPLOAD", &key_only, "dead_letter\n", REVIEW),
        ("BLOCKED_CLAIM", &evidence, "dead_letter\n", REVIEW),
        ("BLOCKED_UPLOAD", &wrong, "", INVALID),
        ("BLOCKED_UPLOAD", &mismatch, "unconfirmed\n", REVIEW),
        ("BLOCKED_UPLOAD", &unknown, "unconfirmed\n", REVIEW),
    ] {
        seed(db, state).await;
        let before = snapshot().await.unwrap();
        for apply in [false, true] {
            run(apply, input, stdout, Some(error));
            assert_eq!(snapshot().await.unwrap(), before, "{state} apply={apply}");
        }
    }

    // A positive remote status only establishes registration.
    for (state, input) in [
        ("DISPATCHING", &evidence),
        ("REMOTE_ACCEPTED", &key_only),
        ("BLOCKED_UPLOAD", &evidence),
        ("BLOCKED_SAVED", &key_only),
    ] {
        seed(db, state).await;
        let before = snapshot().await.unwrap();
        run(false, input, "would_record\n", None);
        assert_eq!(snapshot().await.unwrap(), before);
        run(true, input, "recorded\n", None);
        let after = snapshot().await.unwrap();
        assert_eq!(after.len(), 2);
        for (i, (doc, version)) in after.iter().enumerate() {
            assert_eq!(*version, before[i].1 + 1);
            assert!(!doc.contains(CANARY), "raw evidence persisted");
        }
        let jobs: Value = serde_json::from_str(&after[0].0).unwrap();
        let job = &jobs["jobs"]["L-demo"];
        assert_eq!(job["state"], "submitted");
        assert_eq!(job["submission_id"], "synthetic-receipt");
        assert_eq!(job["failures"], 0);
        assert!(job.get("resume_state").is_none());
        assert_eq!(jobs["jobs"]["other"], json!({"untouched":true}));
        let outbox: Value = serde_json::from_str(&after[1].0).unwrap();
        let entry = &outbox["entries"][KEY];
        assert_eq!(entry["state"], "RECONCILED");
        assert_eq!(entry["remote_ref"], job["submission_id"]);
        assert_eq!(entry["submission_uuid"], UUID);
        assert_eq!(entry["attempts"], 1);
        assert_eq!(outbox["stats"]["reconciled"], 4);
        assert_eq!(outbox["stats"]["reconciled_from_recovery"], 2);
        let history = entry["history"].as_array().unwrap();
        assert_eq!(
            history.len(),
            if matches!(state, "REMOTE_ACCEPTED" | "BLOCKED_SAVED") {
                1
            } else {
                2
            }
        );
        assert_eq!(history.last().unwrap()["state"], "RECONCILED");

        // Each invocation starts a fresh host with no in-memory state.
        for (apply, retry) in [(true, input), (false, &key_only)] {
            run(apply, retry, "already_recorded\n", None);
            assert_eq!(snapshot().await.unwrap(), after);
        }
    }

    #[cfg(unix)]
    check_status_tool(&config, &pool, &evidence).await;

    // Unchanged versions alone cannot prove the preview transaction was read-only.
    seed(db, "REMOTE_ACCEPTED").await;
    let schema = config.schema.as_ref().unwrap();
    sqlx::raw_sql(&format!(
        "ALTER TABLE {schema}.runtime_settings RENAME TO preview_settings;
         CREATE VIEW {schema}.runtime_settings AS SELECT * FROM {schema}.preview_settings
         WHERE current_setting('transaction_read_only') = 'on'
           AND current_setting('transaction_isolation') = 'repeatable read'"
    ))
    .execute(db)
    .await
    .unwrap();
    run(false, &key_only, "would_record\n", None);
    pool.close().await;
}

#[cfg(unix)]
async fn check_status_tool(config: &PgPoolConfig, pool: &PgPoolHandle, evidence: &Value) {
    use pm_data::goldbach_receipt::PendingObservation;
    use pm_domain::goldbach_receipt::Observation;
    use std::{
        fs,
        os::unix::fs::{symlink, DirBuilderExt},
        path::PathBuf,
    };
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root = env::temp_dir().join(config.schema.as_ref().unwrap());
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let _scratch = Scratch(root.clone());
    fs::create_dir(root.join(".git")).unwrap();
    let marker = root.join(".git/goldbach-lease.json");
    let lease = json!({"requested":evidence["requested"],"token":CANARY}).to_string();
    let response = root.join("response");
    fs::write(&response, evidence["status"].to_string()).unwrap();
    let invoke = |apply: bool, expected: &str, success: bool| {
        let mut cmd = host_command();
        cmd.env("GOLDBACH_SITE", "https://synthetic.invalid/desk")
            .env("PROOFMESH_DATABASE_URL", &config.dsn)
            .env("PROOFMESH_RUST_PG_SCHEMA", config.schema.as_ref().unwrap())
            .env_remove("PROOFMESH_DB_SCHEMA")
            .arg("--reconcile-upload")
            .arg("--status-cli")
            .arg(goldbach::fixture("receipt-status.sh"))
            .arg(&root);
        if apply {
            cmd.arg("--apply");
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(json!({"key":KEY}).to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.success(), success);
        assert!(output.stdout == expected.as_bytes());
        assert!(!String::from_utf8_lossy(&output.stderr).contains(CANARY));
    };
    let db = pool.pool();
    let snapshot = || {
        sqlx::query_as::<_,(String,i64)>("SELECT value,version FROM runtime_settings WHERE name IN ('goldbach_gateway_jobs','goldbach_outbox') ORDER BY name").fetch_all(db)
    };
    seed(db, "BLOCKED_UPLOAD").await;
    for name in ["goldbach_gateway_jobs", "goldbach_outbox"] {
        let pending = PendingObservation::start(pool, KEY, 20.)
            .await
            .unwrap()
            .unwrap();
        sqlx::query("UPDATE runtime_settings SET version=version+1 WHERE name=$1")
            .bind(name)
            .execute(db)
            .await
            .unwrap();
        let before = snapshot().await.unwrap();
        assert!(pending
            .finish(
                pool,
                21.,
                Observation {
                    status: &evidence["status"],
                    requested: &evidence["requested"]
                },
                true
            )
            .await
            .is_err());
        assert_eq!(snapshot().await.unwrap(), before);
    }
    let before = snapshot().await.unwrap();
    symlink(&response, &marker).unwrap();
    invoke(true, "", false);
    fs::remove_file(&marker).unwrap();
    assert!(!root.join("calls").exists());
    for mode in ["malformed", "unavailable", "changed"] {
        fs::write(&marker, &lease).unwrap();
        fs::write(root.join(mode), b"").unwrap();
        invoke(true, "", false);
        fs::remove_file(root.join(mode)).unwrap();
        assert_eq!(snapshot().await.unwrap(), before);
    }
    fs::write(&marker, &lease).unwrap();
    invoke(false, "would_record\n", true);
    assert_eq!(snapshot().await.unwrap(), before);
    invoke(true, "recorded\n", true);
    let after = snapshot().await.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&after[0].0).unwrap()["jobs"]["L-demo"]["state"],
        "submitted"
    );
    assert!(after.iter().all(|(value, _)| !value.contains(CANARY)));
    invoke(true, "already_recorded\n", true);
    assert_eq!(snapshot().await.unwrap(), after);
    assert_eq!(
        fs::read_to_string(root.join("calls")).unwrap(),
        "status\n".repeat(5)
    );
}
