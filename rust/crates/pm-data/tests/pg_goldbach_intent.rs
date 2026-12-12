//! Synthetic PG16 exercise for the local submit ledger only.
use pm_data::{
    goldbach_intent::{enqueue, SubmissionIntent},
    PgPoolConfig, PgPoolHandle,
};
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

const KEY: &str = "submit:L-demo:e89a3b0dd43bf0bbcd424be3a0c3d07b";
const UUID: &str = "29e1ad09-2c49-5114-a957-de57b6461217";
const ARTIFACT: &str = "9334ebaf44fb551ff5b14ca48e1de4d667e639e3f140bc9a3c91318ec700558f";
const CERT_KEY: &str = "submit:L-demo:0eb632400ed6f6aad42398ac038357eb";
const CERT_UUID: &str = "bbe19d0b-7680-5881-9b1e-afb036369e7b";
const CERT_ARTIFACT: &str = "d14d762bbef2510c7ef1ec0cb784ae1d27b2bed5654c9539bf54650aeeb006e7";

fn expected_entry(
    key: &str,
    uuid: &str,
    digest: &str,
    version: i32,
    format: &str,
    at: f64,
) -> Value {
    json!({
        "idempotency_key":key, "submission_uuid":uuid, "task_id":"L-demo",
        "action":"submit", "artifact_sha256":digest, "attempt_scope":"",
        "state":"PENDING", "attempts":0, "max_attempts":5, "next_retry_at":0.0,
        "remote_ref":"", "last_error":"", "error_class":"", "metadata":{},
        "payload":{"head":"b".repeat(40), "version":version, "submit_format":format},
        "created_at":at, "updated_at":at,
        "history":[{"state":"PENDING","at":at,"reason":"enqueued"}]
    })
}

#[tokio::test]
async fn concurrent_submit_intents_preserve_the_v1_outbox() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let schema = format!(
        "pm_intent_{}_{}",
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
    let config = PgPoolConfig::new(dsn).with_schema(&schema);
    let local = tokio::task::LocalSet::new();
    let task = local.spawn_local(exercise(config));
    let result = local.run_until(task).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    result.unwrap();
}

async fn snapshot(pool: &PgPoolHandle) -> (String, i64) {
    sqlx::query_as("SELECT value,version FROM runtime_settings WHERE name='goldbach_outbox'")
        .fetch_one(pool.pool())
        .await
        .unwrap()
}

async fn seed(pool: &PgPoolHandle, raw: &str) {
    sqlx::query(
        "UPDATE runtime_settings SET value=$1,version=version+1 WHERE name='goldbach_outbox'",
    )
    .bind(raw)
    .execute(pool.pool())
    .await
    .unwrap();
}

async fn other_settings(pool: &PgPoolHandle) -> Vec<(String, String, i64)> {
    sqlx::query_as(
        "SELECT name,value,version FROM runtime_settings
          WHERE name<>'goldbach_outbox' ORDER BY name",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap()
}

async fn exercise(config: PgPoolConfig) {
    let one = PgPoolHandle::connect(&config).await.unwrap();
    pm_data::apply_schema_migrations(&one, &pm_data::load_schema_bundle().unwrap(), 1.)
        .await
        .unwrap();
    let two = PgPoolHandle::connect(&config).await.unwrap();
    let untouched = other_settings(&one).await;

    let head = "b".repeat(40);
    let source = "a".repeat(64);
    let cert = "c".repeat(64);
    let intent = SubmissionIntent {
        task_id: "L-demo",
        merge_version: 4,
        head: &head,
        submit_format: "source",
        source_sha256: &source,
        kproof_sha256: None,
    };
    let retry = SubmissionIntent {
        merge_version: 5,
        kproof_sha256: Some(""),
        ..intent
    };
    // The legacy regression uses six simultaneous callers. The first payload
    // wins even if the same artifact is submitted with another merge version.
    let (a, b, c, d, e, f) = tokio::join!(
        enqueue(&one, intent, 10.),
        enqueue(&two, retry, 11.),
        enqueue(&one, intent, 10.),
        enqueue(&two, retry, 11.),
        enqueue(&one, intent, 10.),
        enqueue(&two, retry, 11.),
    );
    let results = [a, b, c, d, e, f].map(Result::unwrap);
    let mut revisions = results.each_ref().map(|r| r.outbox_version);
    revisions.sort();
    assert_eq!(revisions, [1, 2, 3, 4, 5, 6]);
    for result in &results {
        assert_eq!(result.created, result.outbox_version == 1);
        assert_eq!(result.identity.idempotency_key, KEY);
        assert_eq!(result.identity.submission_uuid, UUID);
        assert_eq!(result.identity.artifact_sha256, ARTIFACT);
    }
    let first = results.iter().position(|r| r.created).unwrap();
    let (version, at) = if first % 2 == 0 { (4, 10.) } else { (5, 11.) };
    let (raw, revision) = snapshot(&one).await;
    assert_eq!(revision, 6);
    let mut doc: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        doc,
        json!({
            "schema_version":1,
            "stats":{"enqueued":1, "duplicate_suppressed":5, "dispatched":0, "reconciled":0,
                     "reconciled_from_recovery":0, "retried":0, "dead_lettered":0},
            "entries":{(KEY):expected_entry(KEY, UUID, ARTIFACT, version, "source", at)}
        })
    );

    let pending = doc.clone();
    // Preserve a completed legacy entry and a separate action while another
    // connection enqueues a different artifact for the same task.
    let entry = &mut doc["entries"][KEY];
    entry["state"] = json!("RECONCILED");
    entry["attempts"] = json!(2);
    entry["remote_ref"] = json!("synthetic-ref");
    entry["updated_at"] = json!(20.);
    entry["history"] = json!(vec![
        json!({"state":"RECONCILED","at":20.,"reason":"fixture"});
        16
    ]);
    doc["entries"]["claim:fixture"] = json!({"action":"claim","state":"PENDING"});
    doc["stats"]["enqueued"] = json!(2);
    doc["stats"]["reconciled"] = json!(1);
    doc["stats"]["dispatched"] = json!(2);
    doc["stats"]["retried"] = json!(1);
    seed(&one, &doc.to_string()).await;
    let kproof = SubmissionIntent {
        submit_format: "kproof",
        kproof_sha256: Some(&cert),
        ..intent
    };
    let (duplicate, fresh) = tokio::join!(enqueue(&one, retry, 30.), enqueue(&two, kproof, 31.));
    let (duplicate, fresh) = (duplicate.unwrap(), fresh.unwrap());
    assert!(!duplicate.created);
    assert_eq!(duplicate.identity, results[0].identity);
    assert!(fresh.created);
    assert_eq!(fresh.identity.idempotency_key, CERT_KEY);
    assert_eq!(fresh.identity.submission_uuid, CERT_UUID);
    assert_eq!(fresh.identity.artifact_sha256, CERT_ARTIFACT);
    let reopened = PgPoolHandle::connect(&config).await.unwrap();
    let (raw, revision) = snapshot(&reopened).await;
    assert_eq!(revision, 9);
    let stored: Value = serde_json::from_str(&raw).unwrap();
    doc["entries"][CERT_KEY] = expected_entry(CERT_KEY, CERT_UUID, CERT_ARTIFACT, 4, "kproof", 31.);
    doc["stats"]["enqueued"] = json!(3);
    doc["stats"]["duplicate_suppressed"] = json!(6);
    assert_eq!(stored, doc);
    assert!(!raw.contains(&source) && !raw.contains(&cert));

    assert_eq!(other_settings(&one).await, untouched);
    seed(&one, &pending.to_string()).await;
    check_reservation(
        &one,
        &two,
        SubmissionIntent {
            merge_version: version,
            ..intent
        },
    )
    .await;
    seed(&one, &doc.to_string()).await;
    reject_invalid(&one, intent, &doc).await;
}

async fn reject_invalid(pool: &PgPoolHandle, intent: SubmissionIntent<'_>, good: &Value) {
    let before = snapshot(pool).await;
    for bad in [
        SubmissionIntent {
            task_id: "invalid",
            ..intent
        },
        SubmissionIntent {
            merge_version: -1,
            ..intent
        },
        SubmissionIntent {
            head: "invalid",
            ..intent
        },
        SubmissionIntent {
            submit_format: "kproof",
            ..intent
        },
        SubmissionIntent {
            submit_format: "unknown",
            ..intent
        },
        SubmissionIntent {
            source_sha256: "invalid",
            ..intent
        },
        SubmissionIntent {
            kproof_sha256: Some(intent.source_sha256),
            ..intent
        },
    ] {
        assert!(enqueue(pool, bad, 40.).await.is_err());
    }
    for now in [-1., f64::NAN, f64::INFINITY] {
        assert!(enqueue(pool, intent, now).await.is_err());
    }
    assert_eq!(snapshot(pool).await, before);

    let mut wrong = good.clone();
    wrong["entries"][KEY]["submission_uuid"] = json!("different");
    let mut corrupt = vec!["{".to_string(), wrong.to_string()];
    for (path, bad) in [
        ("/schema_version", json!(2)),
        ("/entries", json!([])),
        ("/stats/enqueued", json!(true)),
        ("/stats/duplicate_suppressed", json!(u64::MAX)),
    ] {
        let mut doc = good.clone();
        *doc.pointer_mut(path).unwrap() = bad;
        corrupt.push(doc.to_string());
    }
    for raw in corrupt {
        seed(pool, &raw).await;
        let before = snapshot(pool).await;
        assert!(enqueue(pool, intent, 40.).await.is_err());
        assert_eq!(snapshot(pool).await, before);
    }

    // Force the final write to fail after a valid read and duplicate check.
    seed(pool, &good.to_string()).await;
    let before = snapshot(pool).await;
    sqlx::query(
        "ALTER TABLE runtime_settings ADD CONSTRAINT reject_enqueue
                 CHECK (name <> 'goldbach_outbox') NOT VALID",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    assert!(enqueue(pool, intent, 40.).await.is_err());
    assert_eq!(snapshot(pool).await, before);
}

async fn check_reservation(one: &PgPoolHandle, two: &PgPoolHandle, intent: SubmissionIntent<'_>) {
    use pm_data::{goldbach_intent::reserve_attempt, goldbach_receipt::record_failure};
    use pm_domain::goldbach_retry::{Backoff, Decision, Failure};
    let jobs = json!({"jobs":{"L-demo":{"state":"submitting","head":intent.head,"version":intent.merge_version,"submit_format":"source","account":"Team","outbox_key":KEY,"outbox_uuid":UUID,"submission_id":"","updated":12.}}});
    sqlx::query(
        "INSERT INTO runtime_settings(name,value,version) VALUES ('goldbach_gateway_jobs',$1,1)",
    )
    .bind(jobs.to_string())
    .execute(one.pool())
    .await
    .unwrap();
    let before = snapshot(one).await;
    assert!(reserve_attempt(one, intent, "other", 1, before.1, 13.)
        .await
        .is_err());
    assert!(reserve_attempt(one, intent, "team", 2, before.1, 13.)
        .await
        .is_err());
    assert_eq!(snapshot(one).await, before);
    let (a, b) = tokio::join!(
        reserve_attempt(one, intent, "Team", 1, before.1, 13.),
        reserve_attempt(two, intent, "team", 1, before.1, 13.)
    );
    assert_ne!(a.is_ok(), b.is_ok());
    let version = a.or(b).unwrap().unwrap();
    let sent = snapshot(two).await;
    assert_eq!(version, before.1 + 1);
    assert_eq!(
        reserve_attempt(two, intent, "team", 1, version, 14.)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        record_failure(
            one,
            KEY,
            version,
            14.,
            Failure::Ambiguous,
            Backoff::default(),
            0.5
        )
        .await
        .unwrap(),
        Decision::AwaitEvidence
    );
    assert_eq!(snapshot(one).await, sent);
    let known = Failure::ConfirmedAbsent {
        status: 429,
        retry_after: Some(100.),
    };
    assert_eq!(
        record_failure(one, KEY, version, 15., known, Backoff::default(), 0.5)
            .await
            .unwrap(),
        Decision::DeferUntil(100.)
    );
    let deferred = snapshot(one).await;
    assert_eq!(
        reserve_attempt(two, intent, "team", 1, deferred.1, 99.)
            .await
            .unwrap(),
        None
    );
    assert_eq!(snapshot(one).await, deferred);
    assert_eq!(
        reserve_attempt(two, intent, "team", 1, deferred.1, 100.)
            .await
            .unwrap(),
        Some(deferred.1 + 1)
    );
    let saved: Value = serde_json::from_str(&snapshot(one).await.0).unwrap();
    assert_eq!(saved["stats"]["dispatched"], 2);
    assert_eq!(saved["entries"][KEY]["attempts"], 2);
    assert_eq!(saved["entries"][KEY]["submission_uuid"], UUID);
}
