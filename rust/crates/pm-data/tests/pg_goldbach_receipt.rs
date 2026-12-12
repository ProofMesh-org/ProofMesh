use pm_data::{goldbach_receipt::recover_local, PgPoolConfig, PgPoolHandle};
use pm_domain::goldbach_receipt::{submit_key, Recovery};
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};
#[tokio::test]
async fn recover_stored_receipts_without_dispatch() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let schema = format!(
        "pm_receipt_{}_{}",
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
    let config = PgPoolConfig::new(&dsn).with_schema(&schema);
    let local = tokio::task::LocalSet::new();
    let task = local.spawn_local(exercise(config));
    let result = local.run_until(task).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    result.unwrap();
}
const KEY: &str = "submit:L-demo:5bd862ab97cb0133363a7c0568b26606";
const UUID: &str = "07a90a3e-3e70-5bd5-b07f-8d821156c153";
async fn exercise(config: PgPoolConfig) {
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    pm_data::apply_schema_migrations(&pool, &pm_data::load_schema_bundle().unwrap(), 1.)
        .await
        .unwrap();
    let db = pool.pool();
    assert_eq!(submit_key("L-demo", &"a".repeat(64)).as_deref(), Some(KEY));
    let jobs = json!({"jobs":{"L-demo":{"state":"submitting","account":"Team","head":"b".repeat(40),"version":4,"outbox_key":KEY,"outbox_uuid":UUID,"updated":1.,"submission_id":"","previous_id":"old","submit_format":"source"},"other":{"untouched":true}}});
    let mut outbox = json!({"schema_version":1,"stats":{"reconciled":3,"reconciled_from_recovery":1},"entries":{(KEY):{
        "action":"submit","idempotency_key":KEY,"artifact_sha256":"a".repeat(64),"task_id":"L-demo","state":"DISPATCHING","submission_uuid":UUID,"updated_at":2.,"attempts":1,"remote_ref":"","history":vec![json!({"state":"PENDING"});16],"payload":{"version":4,"head":"b".repeat(40),"submit_format":"source"}}}});
    let save = |name: &'static str, doc: &Value| {
        sqlx::query("INSERT INTO runtime_settings(name,value,version) VALUES($1,$2,1) ON CONFLICT(name) DO UPDATE SET value=EXCLUDED.value,version=runtime_settings.version+1").bind(name).bind(doc.to_string()).execute(db)
    };
    let snapshot = || {
        sqlx::query_as::<_,(String,i64)>("SELECT value,version FROM runtime_settings WHERE name IN ('goldbach_gateway_jobs','goldbach_outbox') ORDER BY name").fetch_all(db)
    };
    save("goldbach_gateway_jobs", &jobs).await.unwrap();
    for state in [
        "PENDING",
        "DISPATCHING",
        "FAILED_RETRYABLE",
        "FAILED_TERMINAL",
    ] {
        outbox["entries"][KEY]["state"] = json!(state);
        save("goldbach_outbox", &outbox).await.unwrap();
        let old = snapshot().await.unwrap();
        assert_eq!(
            recover_local(&pool, KEY, 3.).await.unwrap(),
            if state == "FAILED_TERMINAL" {
                Recovery::DeadLetter
            } else {
                Recovery::Unconfirmed
            }
        );
        assert_eq!(old, snapshot().await.unwrap());
    }
    outbox["entries"][KEY]["state"] = json!("REMOTE_ACCEPTED");
    for id in ["", "old", "bad\nvalue"] {
        outbox["entries"][KEY]["remote_ref"] = json!(id);
        save("goldbach_outbox", &outbox).await.unwrap();
        let old = snapshot().await.unwrap();
        assert!(recover_local(&pool, KEY, 3.).await.is_err());
        assert_eq!(old, snapshot().await.unwrap());
    }
    outbox["entries"][KEY]["remote_ref"] = json!("new");
    save("goldbach_outbox", &outbox).await.unwrap();
    let old = snapshot().await.unwrap();
    assert_eq!(
        pm_data::goldbach_receipt::preview(&pool, KEY, 3., None)
            .await
            .unwrap(),
        Recovery::Recorded
    );
    assert_eq!(old, snapshot().await.unwrap());
    sqlx::query("ALTER TABLE runtime_settings ADD CONSTRAINT stop_recovery CHECK (name<>'goldbach_outbox' OR value NOT LIKE '%RECONCILED%')").execute(db).await.unwrap();
    assert!(recover_local(&pool, KEY, 3.).await.is_err());
    assert_eq!(old, snapshot().await.unwrap());
    sqlx::query("ALTER TABLE runtime_settings DROP CONSTRAINT stop_recovery")
        .execute(db)
        .await
        .unwrap();
    let (a, b) = tokio::join!(recover_local(&pool, KEY, 4.), recover_local(&pool, KEY, 4.));
    assert!(matches!(
        (a.unwrap(), b.unwrap()),
        (Recovery::Recorded, Recovery::AlreadyRecorded)
            | (Recovery::AlreadyRecorded, Recovery::Recorded)
    ));
    let after = snapshot().await.unwrap();
    for i in 0..2 {
        assert_eq!(after[i].1, old[i].1 + 1);
    }
    let saved: Value = serde_json::from_str(&after[0].0).unwrap();
    assert_eq!(saved["jobs"]["L-demo"]["state"], "submitted");
    assert_eq!(saved["jobs"]["L-demo"]["submission_id"], "new");
    assert_eq!(saved["jobs"]["other"], jobs["jobs"]["other"]);
    let doc: Value = serde_json::from_str(&after[1].0).unwrap();
    assert_eq!(doc["entries"][KEY]["history"].as_array().unwrap().len(), 16);
    assert_eq!(doc["entries"][KEY]["attempts"], 1);
    assert_eq!(doc["stats"]["reconciled"], 4);
    assert_eq!(doc["stats"]["reconciled_from_recovery"], 2);
    let fresh = PgPoolHandle::connect(&config).await.unwrap();
    assert_eq!(
        recover_local(&fresh, KEY, 5.).await.unwrap(),
        Recovery::AlreadyRecorded
    );
    assert_eq!(after, snapshot().await.unwrap());

    use pm_data::goldbach_receipt::reconcile;
    use pm_domain::goldbach_receipt::Observation;
    for state in ["DISPATCHING", "FAILED_RETRYABLE"] {
        outbox["entries"][KEY]["state"] = json!(state);
        outbox["entries"][KEY]["remote_ref"] = json!("");
        save("goldbach_outbox", &outbox).await.unwrap();
        save("goldbach_gateway_jobs", &jobs).await.unwrap();
        let original = snapshot().await.unwrap();
        let status = json!({"gap":"L-demo","kind":"prove","handle":"team","state":"accepted","submission_id":"new","diagnostic":"private-diagnostic"});
        let requested = json!({"uploaded":true,"submission_id":"new","head":"b".repeat(40),"token":"private-token"});
        for (field, value) in [
            ("state", "working"),
            ("submission_id", "old"),
            ("state", "unexpected"),
        ] {
            let mut wrong = status.clone();
            wrong[field] = json!(value);
            assert_eq!(
                reconcile(
                    &fresh,
                    KEY,
                    6.,
                    Some(Observation {
                        status: &wrong,
                        requested: &requested
                    })
                )
                .await
                .unwrap(),
                Recovery::Unconfirmed
            );
        }
        for field in ["handle", "gap", "kind"] {
            let mut wrong = status.clone();
            wrong[field] = json!("wrong");
            assert!(reconcile(
                &fresh,
                KEY,
                6.,
                Some(Observation {
                    status: &wrong,
                    requested: &requested
                })
            )
            .await
            .is_err());
        }
        for field in ["uploaded", "submission_id", "head"] {
            let mut wrong = requested.clone();
            wrong[field] = json!("wrong");
            assert_eq!(
                reconcile(
                    &fresh,
                    KEY,
                    6.,
                    Some(Observation {
                        status: &status,
                        requested: &wrong
                    })
                )
                .await
                .unwrap(),
                Recovery::Unconfirmed
            );
        }
        assert_eq!(original, snapshot().await.unwrap());
        assert_eq!(
            reconcile(
                &fresh,
                KEY,
                6.,
                Some(Observation {
                    status: &status,
                    requested: &requested
                })
            )
            .await
            .unwrap(),
            Recovery::Recorded
        );
        let recovered = snapshot().await.unwrap();
        assert!(recovered.iter().all(|(v, _)| !v.contains("private-")));
        assert_eq!(
            serde_json::from_str::<Value>(&recovered[0].0).unwrap()["jobs"]["L-demo"]["state"],
            "submitted"
        );
        assert_eq!(
            recover_local(&fresh, KEY, 7.).await.unwrap(),
            Recovery::AlreadyRecorded
        );
        assert_eq!(recovered, snapshot().await.unwrap());
    }

    use pm_data::goldbach_receipt::record_failure;
    use pm_domain::goldbach_retry::{Backoff, Decision, Failure};
    outbox["stats"]["retried"] = json!(0);
    outbox["stats"]["dead_lettered"] = json!(0);
    outbox["entries"][KEY]["max_attempts"] = json!(3);
    outbox["entries"][KEY]["state"] = json!("DISPATCHING");
    save("goldbach_gateway_jobs", &jobs).await.unwrap();
    for attempts in [1, 3] {
        outbox["entries"][KEY]["attempts"] = json!(attempts);
        save("goldbach_outbox", &outbox).await.unwrap();
        let before = snapshot().await.unwrap();
        let version = before[1].1;
        let policy = Backoff::default();
        assert_eq!(
            record_failure(&pool, KEY, version, 100., Failure::Ambiguous, policy, 0.5)
                .await
                .unwrap(),
            Decision::AwaitEvidence
        );
        assert_eq!(snapshot().await.unwrap(), before);
        let failure = Failure::ConfirmedAbsent {
            status: 429,
            retry_after: Some(250.),
        };
        let (one, two) = tokio::join!(
            record_failure(&pool, KEY, version, 100., failure, policy, 0.5),
            record_failure(&fresh, KEY, version, 100., failure, policy, 0.5)
        );
        assert_ne!(one.is_ok(), two.is_ok());
        assert_eq!(
            one.or(two).unwrap(),
            if attempts == 1 {
                Decision::DeferUntil(250.)
            } else {
                Decision::DeadLetter
            }
        );
        let after = snapshot().await.unwrap();
        assert_eq!(before[0], after[0]);
        assert_eq!(after[1].1, version + 1);
        let stored: Value = serde_json::from_str(&after[1].0).unwrap();
        assert_eq!(stored["entries"][KEY]["submission_uuid"], UUID);
        assert_eq!(stored["entries"][KEY]["attempts"], attempts);
        assert_eq!(
            stored["stats"][if attempts == 1 {
                "retried"
            } else {
                "dead_lettered"
            }],
            1
        );
        assert_eq!(
            stored["entries"][KEY]["history"].as_array().unwrap().len(),
            16
        );
    }

    use pm_data::goldbach_receipt::reopen_for_manual_retry;
    for (field, value) in [
        ("submission_id", json!("already-recorded")),
        ("head", json!("other")),
        ("outbox_uuid", json!("different")),
        ("updated", json!(105.)),
    ] {
        let mut conflict = jobs.clone();
        conflict["jobs"]["L-demo"][field] = value;
        save("goldbach_gateway_jobs", &conflict).await.unwrap();
        let before = snapshot().await.unwrap();
        assert!(reopen_for_manual_retry(&pool, KEY, before[1].1, 101.)
            .await
            .is_err());
        assert_eq!(snapshot().await.unwrap(), before);
    }
    save("goldbach_gateway_jobs", &jobs).await.unwrap();
    let dead = snapshot().await.unwrap();
    let version = dead[1].1;
    let (one, two) = tokio::join!(
        reopen_for_manual_retry(&pool, KEY, version, 101.),
        reopen_for_manual_retry(&fresh, KEY, version, 101.)
    );
    assert!(matches!(
        (one, two),
        (Ok(true), Err(pm_data::DataError::Conflict(_)))
            | (Err(pm_data::DataError::Conflict(_)), Ok(true))
    ));
    let after = snapshot().await.unwrap();
    assert_eq!(after[0], dead[0]);
    assert_eq!(after[1].1, version + 1);
    let doc: Value = serde_json::from_str(&after[1].0).unwrap();
    let entry = &doc["entries"][KEY];
    assert_eq!(entry["state"], "FAILED_RETRYABLE");
    assert_eq!(entry["attempts"], 0);
    assert_eq!(entry["submission_uuid"], UUID);
    assert_eq!(entry["history"][15]["reason"], "manual_retry");
    assert_eq!(doc["stats"]["dead_lettered"], 1);
    assert!(!reopen_for_manual_retry(&fresh, KEY, version + 1, 102.)
        .await
        .unwrap());
    assert_eq!(snapshot().await.unwrap(), after);
}
