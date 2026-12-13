//! Drive the PG ledger using synthetic metadata and local status evidence.
use super::{
    isolated_schema,
    recovery::{record, setup},
};
use pm_data::{
    goldbach_intent::{enqueue, reserve_attempt, SubmissionIntent},
    goldbach_receipt::{reconcile, record_failure, recover_local, reopen_for_manual_retry},
    goldbach_sync::Checkpoint,
    PgPoolHandle, PgRepositories, RuntimeSettingsRepository,
};
use pm_domain::{
    goldbach_receipt::{Observation, Recovery},
    goldbach_retry::{Backoff, Decision, Failure},
    goldbach_sync::{Source, Tier, Update},
    submission_identity::SubmissionIdentity,
};
use serde_json::{json, Value};

fn intent(task_id: &str) -> SubmissionIntent<'_> {
    SubmissionIntent {
        task_id,
        merge_version: 2,
        head: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        source_sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        submit_format: "source",
        kproof_sha256: None,
    }
}

async fn read(pool: &PgPoolHandle, name: &str) -> (Value, i64) {
    let row = PgRepositories::new(pool.clone())
        .read_runtime_setting(name)
        .await
        .unwrap()
        .unwrap();
    (serde_json::from_str(&row.value_json).unwrap(), row.version)
}

async fn save(pool: &PgPoolHandle, name: &str, version: i64, value: &Value) {
    PgRepositories::new(pool.clone())
        .save_runtime_setting_cas(name, version, &value.to_string())
        .await
        .unwrap();
}

async fn pending(pool: &PgPoolHandle, ids: &[&str]) -> Vec<SubmissionIdentity> {
    let mut jobs = json!({"jobs":{}});
    let mut entries = vec![];
    for &id in ids {
        let request = intent(id);
        let result = enqueue(pool, request, 2.).await.unwrap();
        assert!(result.created);
        let identity = result.identity;
        jobs["jobs"][id] = json!({"state":"submitting","account":"Team","updated":2.,"head":request.head,"version":2,"submit_format":"source","submission_id":"","outbox_key":identity.idempotency_key,"outbox_uuid":identity.submission_uuid});
        entries.push(identity);
    }
    save(pool, "goldbach_gateway_jobs", 0, &jobs).await;
    entries
}
const LEDGER: &str = "goldbach_outbox";

async fn reserve(pool: &PgPoolHandle, id: &str, now: f64) -> Option<i64> {
    let version = read(pool, LEDGER).await.1;
    let jobs = read(pool, "goldbach_gateway_jobs").await.1;
    reserve_attempt(pool, intent(id), "Team", jobs, version, now)
        .await
        .unwrap()
}

async fn confirm(
    pool: &PgPoolHandle,
    id: &str,
    identity: &SubmissionIdentity,
    receipt: &str,
    now: f64,
) {
    let key = &identity.idempotency_key;
    let status =
        json!({"gap":id,"handle":"team","kind":"prove","state":"accepted","submission_id":receipt});
    let requested = json!({"uploaded":true,"head":intent(id).head,"submission_id":receipt});
    assert_eq!(
        reconcile(
            pool,
            key,
            now,
            Some(Observation {
                status: &status,
                requested: &requested
            })
        )
        .await
        .unwrap(),
        Recovery::Recorded
    );
    let saved = read(pool, LEDGER).await;
    let entry = &saved.0["entries"][key];
    assert_eq!(entry["state"], "RECONCILED");
    assert_eq!(entry["idempotency_key"], key.as_str());
    assert_eq!(entry["submission_uuid"], identity.submission_uuid);
    assert_eq!(entry["remote_ref"], receipt);
    let jobs = read(pool, "goldbach_gateway_jobs").await;
    assert_eq!(jobs.0["jobs"][id]["submission_id"], receipt);
    assert_eq!(
        recover_local(pool, key, now + 1.).await.unwrap(),
        Recovery::AlreadyRecorded
    );
    assert_eq!(read(pool, LEDGER).await, saved);
    assert_eq!(read(pool, "goldbach_gateway_jobs").await, jobs);
}

fn finished(tier: Tier, at: f64) -> Update {
    Update::Finished {
        tier,
        at,
        checked: if tier == Tier::Full { 7 } else { 1 },
        grace_pauses: 0,
        retirements: u64::from(tier == Tier::Full),
    }
}

#[tokio::test]
async fn pending_uuid_gateway_deadline_and_full_run_survive_reopen() {
    isolated_schema(|config| async move {
        let pool = setup(&config).await;
        let entry = pending(&pool, &["L-demo-2"]).await.remove(0);
        record(&pool, Source::Gateway, finished(Tier::Full, 3.)).await;
        record(&pool, Source::Gateway, Update::RateLimited { until: 7200. }).await;
        pool.close().await;
        let pool = PgPoolHandle::connect(&config).await.unwrap();
        let stored = &read(&pool, LEDGER).await.0["entries"][&entry.idempotency_key];
        assert_eq!(stored["state"], "PENDING");
        assert_eq!(stored["submission_uuid"], entry.submission_uuid);
        let mut tx = pool.begin_read_only().await.unwrap();
        let cursor = Checkpoint::load(&mut tx, Source::Gateway).await.unwrap();
        assert_eq!(cursor.progress().retry_after, 7200.);
        assert_eq!(cursor.progress().last_full_sync_at, 3.);
        assert_eq!(cursor.progress().full_sync_runs, 1);
    })
    .await;
}

#[tokio::test]
async fn busy_submit_defers_only_its_own_key_and_recovers_once() {
    isolated_schema(|config| async move {
        let pool = setup(&config).await;
        let other = PgPoolHandle::connect(&config).await.unwrap();
        let entries = pending(&pool, &["L-first", "L-second"]).await;
        let key = &entries[0].idempotency_key;
        reserve(&pool, "L-first", 100.).await.unwrap();
        let before = read(&other, LEDGER).await;
        let entry = &before.0["entries"][key];
        assert_eq!(entry["state"], "DISPATCHING");
        assert_eq!(entry["attempts"], 1);
        assert_eq!(reserve(&other, "L-first", 101.).await, None);
        assert_eq!(
            recover_local(&other, key, 101.).await.unwrap(),
            Recovery::Unconfirmed
        );
        assert_eq!(read(&pool, LEDGER).await, before);
        reserve(&other, "L-second", 101.).await.unwrap();
        confirm(&other, "L-second", &entries[1], "remote-2", 102.).await;
        assert_eq!(&read(&pool, LEDGER).await.0["entries"][key], entry);
        pool.close().await;
        let fresh = PgPoolHandle::connect(&config).await.unwrap();
        assert_eq!(reserve(&fresh, "L-first", 103.).await, None);
        confirm(&fresh, "L-first", &entries[0], "remote-1", 104.).await;
        let duplicate = enqueue(&fresh, intent("L-first"), 106.).await.unwrap();
        assert!(!duplicate.created);
        assert_eq!(duplicate.identity, entries[0]);
        let doc = read(&fresh, LEDGER).await.0;
        assert_eq!(doc["entries"][key]["attempts"], 1);
        assert_eq!(doc["stats"]["dispatched"], 2);
        assert_eq!(doc["stats"]["reconciled_from_recovery"], 2);
    })
    .await;
}

async fn unavailable(
    pool: &PgPoolHandle,
    key: &str,
    version: i64,
    now: f64,
    base: f64,
) -> Decision {
    record_failure(
        pool,
        key,
        version,
        now,
        Failure::ConfirmedAbsent {
            status: 503,
            retry_after: None,
        },
        Backoff {
            base_seconds: base,
            max_seconds: 16.,
            jitter_ratio: 0.,
        },
        0.5,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn confirmed_failures_exhaust_budget_then_manual_retry_preserves_uuid() {
    isolated_schema(|config| async move {
        let pool = setup(&config).await;
        let id = "L-budget";
        let identity = pending(&pool, &[id]).await.remove(0);
        let key = &identity.idempotency_key;
        let (mut doc, v) = read(&pool, LEDGER).await;
        doc["entries"][key]["max_attempts"] = json!(3);
        save(&pool, LEDGER, v, &doc).await;
        for (attempt, at, decision) in [
            (1, 100., Decision::DeferUntil(104.)),
            (2, 104., Decision::DeferUntil(112.)),
            (3, 112., Decision::DeadLetter),
        ] {
            let version = reserve(&pool, id, at).await.unwrap();
            assert_eq!(unavailable(&pool, key, version, at, 4.).await, decision);
            let after = read(&pool, LEDGER).await;
            let entry = &after.0["entries"][key];
            assert_eq!(entry["attempts"], attempt);
            assert_eq!(entry["submission_uuid"], identity.submission_uuid);
            assert_eq!(after.0["stats"]["dispatched"], attempt);
            let early = match decision {
                Decision::DeferUntil(until) => {
                    assert_eq!(entry["state"], "FAILED_RETRYABLE");
                    assert_eq!(entry["next_retry_at"], until);
                    until - 0.1
                }
                _ => {
                    assert_eq!(entry["state"], "FAILED_TERMINAL");
                    999.
                }
            };
            assert_eq!(reserve(&pool, id, early).await, None);
            assert_eq!(read(&pool, LEDGER).await, after);
        }
        let (doc, v) = read(&pool, LEDGER).await;
        assert_eq!(doc["stats"]["retried"], 2);
        assert_eq!(doc["stats"]["dead_lettered"], 1);
        assert!(reopen_for_manual_retry(&pool, key, v, 1000.).await.unwrap());
        let version = reserve(&pool, id, 1001.).await.unwrap();
        let mut doc = read(&pool, LEDGER).await.0;
        let entry = &mut doc["entries"][key];
        assert_eq!(entry["attempts"], 1);
        assert_eq!(entry["submission_uuid"], identity.submission_uuid);
        // Simulate a crash with a durable receipt before the local commit.
        entry["state"] = json!("REMOTE_ACCEPTED");
        entry["remote_ref"] = json!("receipt");
        entry["history"]
            .as_array_mut()
            .unwrap()
            .push(json!({"state":"REMOTE_ACCEPTED","at":1001.}));
        save(&pool, LEDGER, version, &doc).await;
        assert!(!reopen_for_manual_retry(&pool, key, version + 1, 1002.)
            .await
            .unwrap());
        assert_eq!(reserve(&pool, id, 1002.).await, None);
        assert_eq!(read(&pool, LEDGER).await.0, doc);
        assert_eq!(
            recover_local(&pool, key, 1003.).await.unwrap(),
            Recovery::Recorded
        );
    })
    .await;
}

#[tokio::test]
async fn retryable_submit_and_host_counters_survive_reopen_before_probe() {
    isolated_schema(|config| async move {
        let pool = setup(&config).await;
        let id = "L-recovery";
        let identity = pending(&pool, &[id]).await.remove(0);
        let key = &identity.idempotency_key;
        let version = reserve(&pool, id, 1000.).await.unwrap();
        assert_eq!(
            unavailable(&pool, key, version, 1000., 10.).await,
            Decision::DeferUntil(1010.)
        );
        for update in [
            finished(Tier::Priority, 1000.),
            finished(Tier::Full, 1001.),
            Update::RateLimited { until: 2000. },
        ] {
            record(&pool, Source::Host, update).await;
        }
        pool.close().await;
        let pool = PgPoolHandle::connect(&config).await.unwrap();
        let mut tx = pool.begin_read_only().await.unwrap();
        let host = Checkpoint::load(&mut tx, Source::Host).await.unwrap();
        let p = host.progress();
        assert_eq!(p.retry_after, 2000.);
        assert_eq!(
            (
                p.priority_sync_runs,
                p.priority_checks,
                p.full_sync_runs,
                p.fast_retirements
            ),
            (1, 1, 1, 1)
        );
        tx.commit().await.unwrap();
        let entry = &read(&pool, LEDGER).await.0["entries"][key];
        assert_eq!(entry["state"], "FAILED_RETRYABLE");
        assert_eq!(entry["attempts"], 1);
        assert_eq!(entry["submission_uuid"], identity.submission_uuid);
        assert_eq!(entry["next_retry_at"], 1010.);
        confirm(&pool, id, &identity, "pg16-receipt", 1011.).await;
        let stats = &read(&pool, LEDGER).await.0["stats"];
        assert_eq!(stats["dispatched"], 1);
        assert_eq!(stats["reconciled_from_recovery"], 1);
    })
    .await;
}

#[tokio::test]
async fn pool_policy_priority_interval_and_task_creation_with_submit() {
    use pm_data::PlannerWriteRepository;
    use pm_domain::{goldbach_policy, goldbach_sync::Decision as Due, CreateTaskDbParams};
    isolated_schema(|config| async move {
        let pool = setup(&config).await;
        let repo = PgRepositories::new(pool.clone());
        let id = "L-demo-1";
        save(
            &pool,
            "pool",
            0,
            &json!({"focus_limit":2,"ids":[id,"L-demo-2"]}),
        )
        .await;
        let settings = repo
            .read_runtime_settings(&["pool", "policy"])
            .await
            .unwrap();
        let snap = goldbach_policy::snapshot(&settings, 3).unwrap();
        assert_eq!(snap.value.focus_limit, 2);
        assert_eq!(snap.candidates, [id, "L-demo-2"]);
        let identity = pending(&pool, &[id]).await.remove(0);
        assert_eq!(
            read(&pool, LEDGER).await.0["entries"][&identity.idempotency_key]["state"],
            "PENDING"
        );
        reserve(&pool, id, 1001.).await.unwrap();
        confirm(&pool, id, &identity, "sub-1", 1003.).await;
        let mut tx = pool.begin_read_write().await.unwrap();
        let host = Checkpoint::load(&mut tx, Source::Host).await.unwrap();
        assert_eq!(
            host.progress().due(1000., 3600., 15.),
            Due::Run(Tier::Priority)
        );
        let host = host
            .commit(tx, finished(Tier::Priority, 1000.))
            .await
            .unwrap();
        assert_eq!(host.progress().due(1005., 3600., 15.), Due::Idle);
        let task = repo
            .create_root_task(&CreateTaskDbParams {
                task_id: id.into(),
                root_node_id: "root-demo".into(),
                module_name: "Conjectures.Demo.GapOne".into(),
                frozen_statement: "True".into(),
                imports: vec![],
                backend: "mock".into(),
                allowed_imports: vec![],
                shared_prelude: String::new(),
                owner_planner: None,
                co_planners: vec![],
                priority: 10,
                tags: vec![],
                dispatch_enabled: true,
            })
            .await
            .unwrap();
        assert_eq!(task.task_id, id);
    })
    .await;
}

#[tokio::test]
async fn stale_first_insert_and_completed_replay_keep_one_reservation() {
    isolated_schema(|config| async move {
        let pool = setup(&config).await;
        // Simulate a zero-row first insert in enqueue's ON CONFLICT path.
        sqlx::raw_sql(
            "CREATE SEQUENCE insert_calls;
        CREATE FUNCTION miss_once() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            IF nextval('insert_calls')=1 THEN RETURN NULL; END IF;
            RETURN NEW;
        END $$;
        CREATE TRIGGER first_miss BEFORE INSERT ON runtime_settings FOR EACH ROW
            WHEN (NEW.name='goldbach_outbox') EXECUTE FUNCTION miss_once();",
        )
        .execute(pool.pool())
        .await
        .unwrap();
        let id = "L-duplicate";
        let identity = pending(&pool, &[id]).await.remove(0);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT last_value FROM insert_calls")
                .fetch_one(pool.pool())
                .await
                .unwrap(),
            2
        );
        let enqueue_again = || enqueue(&pool, intent(id), 3.);
        let results = tokio::join!(
            enqueue_again(),
            enqueue_again(),
            enqueue_again(),
            enqueue_again(),
            enqueue_again()
        );
        for result in [results.0, results.1, results.2, results.3, results.4] {
            let duplicate = result.unwrap();
            assert!(!duplicate.created);
            assert_eq!(duplicate.identity, identity);
        }
        assert_eq!(
            read(&pool, LEDGER).await.0["stats"]["duplicate_suppressed"],
            5
        );
        reserve(&pool, id, 4.).await.unwrap();
        confirm(&pool, id, &identity, "receipt", 5.).await;
        let replay = enqueue(&pool, intent(id), 7.).await.unwrap();
        assert!(!replay.created);
        assert_eq!(replay.identity, identity);
        assert_eq!(
            recover_local(&pool, &identity.idempotency_key, 7.)
                .await
                .unwrap(),
            Recovery::AlreadyRecorded
        );
        let ledger = read(&pool, LEDGER).await.0;
        assert_eq!(ledger["stats"]["duplicate_suppressed"], 6);
        assert_eq!(ledger["stats"]["dispatched"], 1);
        assert_eq!(ledger["entries"][&identity.idempotency_key]["attempts"], 1);
    })
    .await;
}

#[tokio::test]
async fn clearing_one_deadline_preserves_other_cursor_and_legacy_row() {
    isolated_schema(|config| async move {
        let pool = setup(&config).await;
        let legacy = json!({"last_full_sync_at":6000.,"retry_after":9600.});
        save(&pool, "goldbach_sync_state", 0, &legacy).await;
        for (source, full, priority, until) in [
            (Source::Host, 5600., 5620., 6300.),
            (Source::Gateway, 6000., 6005., 6600.),
        ] {
            record(&pool, source, finished(Tier::Full, full)).await;
            record(&pool, source, finished(Tier::Priority, priority)).await;
            record(&pool, source, Update::RateLimited { until }).await;
        }
        // Model the legacy operator's explicit settings CAS, separate from
        // normal scheduler completion (which cannot bypass a live deadline).
        for source in [Source::Host, Source::Gateway] {
            let (mut state, v) = read(&pool, source.key()).await;
            state["retry_after"] = json!(0.);
            save(&pool, source.key(), v, &state).await;
            if source == Source::Host {
                record(&pool, Source::Host, finished(Tier::Full, 6010.)).await;
                assert_eq!(
                    read(&pool, Source::Gateway.key()).await.0["retry_after"],
                    6600.
                );
                record(&pool, Source::Host, Update::RateLimited { until: 6700. }).await;
            }
        }
        pool.close().await;
        let pool = PgPoolHandle::connect(&config).await.unwrap();
        let mut tx = pool.begin_read_only().await.unwrap();
        for (source, full, priority, until) in [
            (Source::Host, 6010., 5620., 6700.),
            (Source::Gateway, 6000., 6005., 0.),
        ] {
            let checkpoint = Checkpoint::load(&mut tx, source).await.unwrap();
            let p = checkpoint.progress();
            assert_eq!(
                (p.last_full_sync_at, p.last_priority_sync_at, p.retry_after),
                (full, priority, until)
            );
        }
        tx.commit().await.unwrap();
        assert_eq!(read(&pool, "goldbach_sync_state").await, (legacy, 1));
    })
    .await;
}
