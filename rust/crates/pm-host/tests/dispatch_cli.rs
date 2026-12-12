#![cfg(unix)]
use pm_data::{
    goldbach_intent::{enqueue, Sender, SubmissionIntent},
    PgPoolConfig, PgPoolHandle,
};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::Write,
    os::fd::AsRawFd,
    path::Path,
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};
const TOOL: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/dispatch-runner.sh"
);
const SOURCE: &str = "synthetic-source\n";

#[tokio::test]
async fn dispatch_once_and_recover_without_replay() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(), Ok("1"));
        return;
    };
    let schema = format!(
        "pm_dispatch_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();
    let state = env::temp_dir().canonicalize().unwrap().join(&schema);
    fs::create_dir(&state).unwrap();
    let local = tokio::task::LocalSet::new();
    let task = local.spawn_local(exercise(
        PgPoolConfig::new(dsn).with_schema(&schema),
        state.clone(),
    ));
    let result = local.run_until(task).await;
    fs::remove_dir_all(state).unwrap();
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    result.unwrap();
}
fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .env_clear()
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().into()
}
async fn setting(pool: &PgPoolHandle, name: &str, v: Value) {
    sqlx::query("INSERT INTO runtime_settings(name,value,version) VALUES($1,$2,1) ON CONFLICT(name) DO UPDATE SET value=excluded.value,version=runtime_settings.version+1").bind(name).bind(v.to_string()).execute(pool.pool()).await.unwrap();
}
async fn get(pool: &PgPoolHandle, name: &str) -> Value {
    let v: String = sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name=$1")
        .bind(name)
        .fetch_one(pool.pool())
        .await
        .unwrap();
    serde_json::from_str(&v).unwrap()
}
async fn exercise(config: PgPoolConfig, state: std::path::PathBuf) {
    let pool = PgPoolHandle::connect_isolated(&config).await.unwrap();
    pm_data::apply_schema_migrations(&pool, &pm_data::load_schema_bundle().unwrap(), 1.)
        .await
        .unwrap();
    let repo = state.join("L-demo");
    let meta = repo.join(".git");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-b", "fixture"]);
    git(&repo, &["commit", "--allow-empty", "-m", "base"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    let target = "lean/Conjectures/Area/Demo.lean";
    let file = repo.join(target);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, SOURCE).unwrap();
    git(&repo, &["add", target]);
    git(&repo, &["commit", "-m", "fixture"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let gap = json!({"id":"L-demo","module":"Conjectures.Area.Demo","statement":"True","file":target,"proved":false});
    let lease = json!({"gap":gap,"token":"x".repeat(43),"handle":"team","kind":"prove","problem":"goldbach","branch":"fixture","base":base});
    let marker = meta.join("goldbach-lease.json");
    fs::write(&marker, lease.to_string()).unwrap();
    fs::write(meta.join("scenario"), "accepted").unwrap();
    sqlx::query("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,status,merged_source,merge_version,dispatch_enabled) VALUES('L-demo','Conjectures.Area.Demo','True','[]','lean','PREFLIGHT_PASSED',$1,1,1)").bind(SOURCE).execute(pool.pool()).await.unwrap();
    sqlx::query("INSERT INTO nodes(node_id,task_id,statement,imports,status) VALUES('root','L-demo','True','[]','OPEN')").execute(pool.pool()).await.unwrap();
    setting(&pool, "goldbach_account", json!("team")).await;
    setting(&pool, "goldbach_claim_mode", json!("before_submit")).await;
    setting(&pool, "goldbach_submit_format", json!("source")).await;
    setting(&pool,"goldbach_gateway_catalogue",json!({"catalogue":{"L-demo":{"gap":gap,"root":"root","problem":"goldbach","inactive":false}}})).await;
    let identity = enqueue(
        &pool,
        SubmissionIntent {
            task_id: "L-demo",
            merge_version: 1,
            head: &head,
            submit_format: "source",
            source_sha256: "f411dcca00abd8af2a0c1d450e8755fcf83edb3fdcb6b8d7dab8f45f462672ac",
            kproof_sha256: None,
        },
        1.,
    )
    .await
    .unwrap()
    .identity;
    let key = identity.idempotency_key;
    let jobs = json!({"jobs":{"L-demo":{"root":"root","state":"submitting","account":"team","submission_id":"","head":head,"model":"demo","harness":"other","version":1,"submit_format":"source","updated":1.,"outbox_key":key,"outbox_uuid":identity.submission_uuid}}});
    setting(&pool, "goldbach_gateway_jobs", jobs.clone()).await;
    let original = get(&pool, "goldbach_outbox").await;
    let command = || {
        let mut c = Command::new(env!("CARGO_BIN_EXE_pm-host"));
        c.env_clear()
            .env("PROOFMESH_DATABASE_URL", &config.dsn)
            .env("PROOFMESH_RUST_PG_SCHEMA", config.schema.as_ref().unwrap())
            .env("GOLDBACH_SITE", "https://fixture.invalid")
            .env("GH_TOKEN", "private-canary");
        c
    };
    let run = |apply: bool, enabled: bool, expected: &str| {
        let ok = matches!(expected, "recorded\n" | "would_dispatch\n");
        let mut c = command();
        c.args(["--dispatch-goldbach", TOOL])
            .arg(&state)
            .args(["L-demo", &key]);
        if apply {
            c.arg("--apply");
        }
        if enabled {
            c.env("PROOFMESH_GOLDBACH_SENDER", "source-v2");
        }
        let output = c.output().unwrap();
        assert!(![&output.stdout, &output.stderr]
            .iter()
            .any(|s| String::from_utf8_lossy(s).contains("private-canary")));
        assert_eq!(
            output.status.success(),
            ok,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, expected.as_bytes());
    };
    run(true, true, ""); // no L2
    sqlx::query("INSERT INTO verifications(node_id,lease_epoch,tier,backend,ok,guard_ok,duration_ms,lean_error_digest,verifiable_fact,compiler_checked) VALUES('root',0,'L2','docker',1,1,1,'','',1)").execute(pool.pool()).await.unwrap();
    run(true, false, "");
    let sender = Sender::acquire(&pool).await.unwrap();
    run(true, true, "");
    drop(sender);
    let lock = fs::File::open(state.join("gateway.lock")).unwrap();
    // SAFETY: the test holds the file across the competing CLI call.
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    run(true, true, "");
    drop(lock);
    for (name, bad, good) in [
        ("goldbach_claim_mode", "disabled", "before_submit"),
        ("goldbach_account", "other", "team"),
        ("goldbach_submit_format", "kproof", "source"),
    ] {
        setting(&pool, name, json!(bad)).await;
        run(true, true, "");
        setting(&pool, name, json!(good)).await;
    }
    for name in ["requested", "pending_token"] {
        let mut ambiguous = lease.clone();
        ambiguous[name] = json!({});
        fs::write(&marker, ambiguous.to_string()).unwrap();
        run(true, true, "");
    }
    let mut stale = lease.clone();
    stale["gap"]["statement"] = json!("False");
    fs::write(&marker, stale.to_string()).unwrap();
    run(true, true, "");
    fs::write(&marker, lease.to_string()).unwrap();
    fs::write(&file, "wrong").unwrap();
    run(true, true, "");
    fs::write(&file, SOURCE).unwrap();
    fs::write(repo.join("extra"), "unexpected").unwrap();
    run(true, true, "");
    fs::remove_file(repo.join("extra")).unwrap();
    let calls = meta.join("calls");
    assert!(!calls.exists());
    run(false, false, "would_dispatch\n");
    assert_eq!(fs::read_to_string(&calls).unwrap(), "status\n");
    assert_eq!(get(&pool, "goldbach_outbox").await, original);
    // Lose the process after the durable reservation, before invoking submit.
    let mut first = Sender::acquire(&pool).await.unwrap();
    let plan = first.prepare("L-demo").await.unwrap();
    setting(&pool, "goldbach_gateway_jobs", jobs.clone()).await;
    assert!(first
        .reserve(&plan, pm_router::now_seconds())
        .await
        .is_err());
    let plan = first.prepare("L-demo").await.unwrap();
    assert!(first
        .reserve(&plan, pm_router::now_seconds())
        .await
        .unwrap()
        .is_some());
    drop(first);
    run(true, true, "");
    assert_eq!(fs::read_to_string(&calls).unwrap(), "status\n");
    assert_eq!(
        get(&pool, "goldbach_outbox").await["entries"][&key]["state"],
        "DISPATCHING"
    );
    for mode in [
        "accepted",
        "rejected",
        "working",
        "malformed",
        "failed",
        "disconnect",
    ] {
        setting(&pool, "goldbach_gateway_jobs", jobs.clone()).await;
        setting(&pool, "goldbach_outbox", original.clone()).await;
        fs::write(&calls, "").unwrap();
        fs::write(&marker, lease.to_string()).unwrap();
        fs::write(meta.join("scenario"), mode).unwrap();
        let _ = fs::remove_file(meta.join("sent"));
        let confirmed = matches!(mode, "accepted" | "rejected");
        run(
            true,
            true,
            match mode {
                "accepted" | "rejected" => "recorded\n",
                "working" => "unconfirmed\n",
                _ => "",
            },
        );
        run(true, true, "");
        let ledger = get(&pool, "goldbach_outbox").await;
        let entry = &ledger["entries"][&key];
        assert_eq!(entry["attempts"], 1);
        assert_eq!(
            entry["state"],
            if confirmed {
                "RECONCILED"
            } else {
                "DISPATCHING"
            }
        );
        assert_eq!(
            get(&pool, "goldbach_gateway_jobs").await["jobs"]["L-demo"]["state"],
            if confirmed { "submitted" } else { "submitting" }
        );
        let interrupted = matches!(mode, "failed" | "disconnect");
        assert_eq!(
            fs::read_to_string(&calls).unwrap(),
            if interrupted {
                "status\nsubmit\n"
            } else {
                "status\nsubmit\nstatus\n"
            }
        );
        if mode == "disconnect" {
            let mut child = command()
                .args(["--reconcile-upload", "--status-cli", TOOL])
                .arg(&repo)
                .arg("--apply")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(json!({"key":key}).to_string().as_bytes())
                .unwrap();
            assert_eq!(child.wait_with_output().unwrap().stdout, b"recorded\n");
            run(true, true, "");
            assert_eq!(
                fs::read_to_string(&calls).unwrap(),
                "status\nsubmit\nstatus\n"
            );
        }
    }

    // Independent first-upload case. Start from the claim alone, with no
    // Python gateway, pending submit record or model supplied on argv.
    let claim_key = "claim:L-demo:89322347d7111b822d6baba7dbd22893";
    let claimed = json!({"jobs":{"L-demo":{"state":"claimed","account":"team","root":"root","attempt":0,"version":0,"updated":1.,"submission_id":"","claim_outbox_key":claim_key}}});
    let claim = json!({"action":"claim","task_id":"L-demo","attempt_scope":"attempt-0:team","state":"RECONCILED",
        "remote_ref":"fixture","idempotency_key":claim_key,"payload":{"problem":"goldbach","account":"team"}});
    let ledger = json!({"schema_version":1,"entries":{(claim_key):claim},"stats":{}});
    sqlx::query("UPDATE nodes SET status='VERIFIED',contributor='synthetic',model_id='demo',harness='other' WHERE node_id='root'").execute(pool.pool()).await.unwrap();
    setting(&pool, "goldbach_gateway_jobs", claimed.clone()).await;
    fs::write(&calls, "").unwrap();
    fs::write(&marker, lease.to_string()).unwrap();
    fs::remove_file(meta.join("sent")).unwrap();
    fs::write(meta.join("scenario"), "accepted").unwrap();
    let stage = |apply: bool, expected: &str| {
        let mut c = command();
        c.args(["--dispatch-goldbach", "--stage", TOOL])
            .arg(&state)
            .args(["L-demo", &head]);
        if apply {
            c.env("PROOFMESH_GOLDBACH_SENDER", "source-v2")
                .arg("--apply");
        }
        let output = c.output().unwrap();
        assert_eq!(
            output.status.success(),
            !expected.is_empty(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, expected.as_bytes());
    };
    stage(true, ""); // Existing submission, missing claim
    setting(&pool, "goldbach_outbox", ledger.clone()).await;
    stage(false, &format!("would_stage {key}\n"));
    assert_eq!(get(&pool, "goldbach_gateway_jobs").await, claimed);
    assert_eq!(get(&pool, "goldbach_outbox").await, ledger);
    sqlx::query("ALTER TABLE runtime_settings ADD CONSTRAINT reject_stage CHECK(name!='goldbach_outbox' OR value NOT LIKE '%PENDING%')").execute(pool.pool()).await.unwrap();
    stage(true, "");
    assert_eq!(get(&pool, "goldbach_gateway_jobs").await, claimed);
    assert_eq!(get(&pool, "goldbach_outbox").await, ledger);
    sqlx::query("ALTER TABLE runtime_settings DROP CONSTRAINT reject_stage")
        .execute(pool.pool())
        .await
        .unwrap();
    stage(true, &format!("staged {key}\n"));
    stage(true, "");
    assert_eq!(
        get(&pool, "goldbach_outbox").await["entries"][&key]["state"],
        "PENDING"
    );
    assert_eq!(
        get(&pool, "goldbach_gateway_jobs").await["jobs"]["L-demo"]["outbox_uuid"],
        identity.submission_uuid
    );
    assert_eq!(
        fs::read_to_string(&calls).unwrap(),
        "status\nstatus\nstatus\n"
    );
    run(true, true, "recorded\n");
    run(true, true, "");
    assert_eq!(
        fs::read_to_string(&calls).unwrap(),
        "status\nstatus\nstatus\nstatus\nsubmit\nstatus\n"
    );
}
