//! #725 B-batch E1 (#826, #833): real PostgreSQL 16 contract for the hardened
//! server-side closeout delivery ledger — atomic transaction checks, 8x
//! concurrent replay, cross-work-id plain `new` dedup, long multibyte
//! directions (>2704B B-tree limit), event attribution & producer kinds,
//! expired/revoked/paused lease rejection, post-handoff backfill under a newer
//! epoch, subtree `node_scope`, keyset pagination (>200 rows), optimistic
//! concurrency (`review_version`), append-only triggers, and legacy `0013` ->
//! `0014` upgrade + rollback.

#[path = "common/bootstrap.rs"]
mod bootstrap;

use pm_data::{DataError, PgPoolConfig, PgPoolHandle, PgRepositories, ResearchCloseoutRepository};
use pm_domain::research_closeout::{
    direction_sha256, CloseoutDeliveryAuthorityCheck, CloseoutDeliveryEventRecord,
    CloseoutDeliveryRecord, RecordCloseoutDeliveryOutcome,
};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static SCHEMA_SEQ: AtomicU64 = AtomicU64::new(0);

fn test_dsn() -> Option<String> {
    let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    match std::env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => Some(dsn),
        _ if required => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
        }
        _ => None,
    }
}

fn fresh_schema(tag: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = SCHEMA_SEQ.fetch_add(1, Ordering::Relaxed);
    format!(
        "pm_co_{tag}_{}_{}_{}",
        std::process::id(),
        nanos % 1_000_000_000,
        seq
    )
}

async fn drop_schema(dsn: &str, schema: &str) {
    if let Ok(admin) = PgPoolHandle::connect(&PgPoolConfig::new(dsn)).await {
        let _ = sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .execute(admin.pool())
            .await;
        admin.close().await;
    }
}

fn delivery(work_id: u64, member: &str, direction: &str) -> CloseoutDeliveryRecord {
    CloseoutDeliveryRecord {
        delivery_id: 0,
        project_id: "p".into(),
        task_id: "t".into(),
        target_version: 2,
        direction: direction.into(),
        direction_sha256: direction_sha256(direction),
        input_fingerprint: format!("ctx-{work_id}"),
        attempt_purpose: "new".into(),
        work_id,
        member_id: member.into(),
        instance_id: format!("{member}:inst"),
        epoch: 3,
        event_ids: vec![],
        status: "delivered_pending_review".into(),
        review_version: 0,
        supersedes_delivery_id: None,
        created_at: 100.0,
        updated_at: 100.0,
    }
}

fn event(actor: &str, role: &str, action: &str, at: f64) -> CloseoutDeliveryEventRecord {
    CloseoutDeliveryEventRecord {
        event_id: 0,
        delivery_id: 0,
        actor_member: actor.into(),
        actor_role: role.into(),
        action: action.into(),
        note: String::new(),
        created_at: at,
    }
}

fn check(now: f64) -> CloseoutDeliveryAuthorityCheck {
    CloseoutDeliveryAuthorityCheck {
        node_scope: vec![],
        now,
        viewer_privileged: false,
    }
}

async fn seed_base(pool: &PgPoolHandle) {
    for stmt in [
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,co_planners,tags,merged_source) \
         VALUES ('t','Demo','True','[\"Mathlib\"]','lean','owner','[]','[]','')",
        "INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports) \
         VALUES ('t','root',NULL,'OPEN','True','[]'), \
                ('t','child','root','OPEN','True','[]'), \
                ('t','grand','child','OPEN','True','[]'), \
                ('t','outside',NULL,'OPEN','True','[]')",
        "UPDATE nodes SET version = 2 WHERE task_id = 't'",
        "INSERT INTO exploration_settings(task_id,enabled,max_active,draft_limit) VALUES ('t',1,10,5)",
    ] {
        sqlx::query(stmt).execute(pool.pool()).await.expect("seed base");
    }
}

#[allow(clippy::too_many_arguments)]
async fn seed_order(
    pool: &PgPoolHandle,
    work_id: i64,
    node_id: &str,
    version: i32,
    direction: &str,
    status: &str,
    operator: Option<&str>,
    agent: Option<&str>,
    epoch: i32,
    expires_at: Option<f64>,
) {
    sqlx::query(
        "INSERT INTO explorations(work_id,task_id,node_id,version,direction,delegated_by,\
         planner_agent,operations,minutes,token_budget,status,operator,agent,epoch,expires_at,created_at) \
         VALUES ($1,'t',$2,$3,$4,'pl','pl','[]',30,1000,$5,$6,$7,$8,$9,1)",
    )
    .bind(work_id)
    .bind(node_id)
    .bind(version)
    .bind(direction)
    .bind(status)
    .bind(operator)
    .bind(agent)
    .bind(epoch)
    .bind(expires_at)
    .execute(pool.pool())
    .await
    .expect("seed order");
}

async fn seed_ev(
    pool: &PgPoolHandle,
    event_id: i64,
    work_id: i64,
    operator: &str,
    agent: &str,
    epoch: i32,
    kind: &str,
) {
    sqlx::query(
        "INSERT INTO exploration_events(event_id,work_id,operator,agent,epoch,kind,content,created_at) \
         VALUES ($1,$2,$3,$4,$5,$6,'body',1)",
    )
    .bind(event_id)
    .bind(work_id)
    .bind(operator)
    .bind(agent)
    .bind(epoch)
    .bind(kind)
    .execute(pool.pool())
    .await
    .expect("seed event");
}

#[tokio::test]
async fn postgres_closeout_hardened_contract_and_concurrency() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let schema = fresh_schema("main");
    let cfg = PgPoolConfig::new(&dsn).with_schema(&schema);
    bootstrap::migrate(&cfg).await;
    let pool = PgPoolHandle::connect(&cfg).await.expect("connect");
    seed_base(&pool).await;
    let repo = PgRepositories::new(pool.clone());

    // 1) Long multibyte Chinese + ASCII multiline direction (>2704B PG B-tree limit).
    let long_dir = format!(
        "方向B：{}\n第二行：{}",
        "哥德巴赫奇偶墙".repeat(180),
        "x".repeat(400)
    );
    assert!(long_dir.len() > 3500 && long_dir.chars().count() < 4096);
    seed_order(
        &pool,
        1,
        "root",
        2,
        &long_dir,
        "LEASED",
        Some("ada"),
        Some("ada:inst"),
        3,
        Some(9999.0),
    )
    .await;
    seed_ev(&pool, 10, 1, "ada", "ada:inst", 3, "claimed").await;
    seed_ev(&pool, 11, 1, "ada", "ada:inst", 3, "observation").await;
    seed_ev(&pool, 12, 1, "ada", "ada:inst", 2, "observation").await; // old epoch
    seed_ev(&pool, 13, 1, "bo", "bo:inst", 3, "observation").await; // wrong operator
    seed_ev(&pool, 14, 1, "host", "host", 3, "candidate_rejected").await; // disallowed kind

    // Foreign epoch / operator / disallowed kind events rejected atomically.
    for bad_ids in [vec![10, 12], vec![10, 13], vec![10, 14], vec![999]] {
        let mut rec = delivery(1, "ada", &long_dir);
        rec.event_ids = bad_ids.clone();
        let out = repo
            .record_closeout_delivery(
                &rec,
                &event("ada", "prover", "submitted", 100.0),
                &check(100.0),
            )
            .await
            .expect("call");
        assert!(
            matches!(out, RecordCloseoutDeliveryOutcome::InvalidEvents { .. }),
            "{bad_ids:?} -> {out:?}"
        );
    }

    // u64::MAX event_id rejected cleanly.
    let mut huge = delivery(1, "ada", &long_dir);
    huge.event_ids = vec![u64::MAX];
    assert!(repo
        .record_closeout_delivery(
            &huge,
            &event("ada", "prover", "submitted", 100.0),
            &check(100.0)
        )
        .await
        .is_err());

    // 2) 8x concurrent identical submission (with unsorted/duplicate event_ids): 1 created, 7 replay, 1 audit event.
    let mut handles = Vec::new();
    for i in 0..8 {
        let r = repo.clone();
        let mut rec = delivery(1, "ada", &long_dir);
        rec.event_ids = if i % 2 == 0 {
            vec![11, 10, 11]
        } else {
            vec![10, 11]
        };
        handles.push(tokio::spawn(async move {
            r.record_closeout_delivery(
                &rec,
                &event("ada", "prover", "submitted", 100.0),
                &check(100.0),
            )
            .await
            .expect("record")
        }));
    }
    let mut created_count = 0;
    let mut ids = HashSet::new();
    for h in handles {
        match h.await.unwrap() {
            RecordCloseoutDeliveryOutcome::Stored {
                delivery: d,
                created,
            } => {
                if created {
                    created_count += 1;
                }
                ids.insert(d.delivery_id);
                assert_eq!(d.event_ids, vec![10, 11]);
                assert_eq!(d.direction_sha256, direction_sha256(&long_dir));
                assert_eq!(d.review_version, 0);
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }
    assert_eq!(created_count, 1);
    assert_eq!(ids.len(), 1);
    let d1_id = *ids.iter().next().unwrap();
    let ev_cnt: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM research_closeout_delivery_events WHERE delivery_id = $1",
    )
    .bind(d1_id)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(ev_cnt, 1);

    // Replay with different content -> ReceiptContentConflict.
    let mut diff = delivery(1, "ada", &long_dir);
    diff.event_ids = vec![10];
    let out = repo
        .record_closeout_delivery(
            &diff,
            &event("ada", "prover", "submitted", 101.0),
            &check(101.0),
        )
        .await
        .unwrap();
    assert!(matches!(
        out,
        RecordCloseoutDeliveryOutcome::ReceiptContentConflict
    ));

    // 3) Cross-work-id concurrent plain `new` same fingerprint: 1 winner, 1 DuplicateBlocked (redacted for other member).
    seed_order(
        &pool,
        2,
        "root",
        2,
        &long_dir,
        "LEASED",
        Some("ada"),
        Some("ada:inst"),
        3,
        Some(9999.0),
    )
    .await;
    seed_order(
        &pool,
        3,
        "root",
        2,
        &long_dir,
        "LEASED",
        Some("bo"),
        Some("bo:inst"),
        3,
        Some(9999.0),
    )
    .await;
    let mut r_a = delivery(2, "ada", &long_dir);
    r_a.input_fingerprint = "shared-fp".into();
    let mut r_b = delivery(3, "bo", &long_dir);
    r_b.input_fingerprint = "shared-fp".into();
    let ev_a = event("ada", "prover", "submitted", 110.0);
    let ev_b = event("bo", "prover", "submitted", 110.0);
    let chk_110 = check(110.0);
    let (oa, ob) = tokio::join!(
        repo.record_closeout_delivery(&r_a, &ev_a, &chk_110),
        repo.record_closeout_delivery(&r_b, &ev_b, &chk_110),
    );
    let (oa, ob) = (oa.unwrap(), ob.unwrap());
    let winners = [&oa, &ob]
        .iter()
        .filter(|o| {
            matches!(
                o,
                RecordCloseoutDeliveryOutcome::Stored { created: true, .. }
            )
        })
        .count();
    let blocked = [&oa, &ob]
        .iter()
        .filter_map(|o| match o {
            RecordCloseoutDeliveryOutcome::DuplicateBlocked { reason } => Some(reason.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(winners, 1, "{oa:?} {ob:?}");
    assert_eq!(blocked.len(), 1);
    assert!(
        blocked[0].contains("held by another member"),
        "must redact cross-member id: {}",
        blocked[0]
    );
    assert!(!blocked[0].contains("ada") && !blocked[0].contains("bo"));
    // Explicit `repair` passes for the loser.
    let mut loser = if matches!(oa, RecordCloseoutDeliveryOutcome::DuplicateBlocked { .. }) {
        r_a
    } else {
        r_b
    };
    loser.attempt_purpose = "repair".into();
    let rep = repo
        .record_closeout_delivery(
            &loser,
            &event(&loser.member_id, "prover", "submitted", 111.0),
            &check(111.0),
        )
        .await
        .unwrap();
    assert!(matches!(
        rep,
        RecordCloseoutDeliveryOutcome::Stored { created: true, .. }
    ));

    // 4) Expired, paused, and revoked leases rejected; post-handoff backfill under newer epoch allowed.
    seed_order(
        &pool,
        4,
        "root",
        2,
        "B",
        "LEASED",
        Some("ada"),
        Some("ada:inst"),
        3,
        Some(50.0),
    )
    .await;
    let out = repo
        .record_closeout_delivery(
            &delivery(4, "ada", "B"),
            &event("ada", "prover", "submitted", 100.0),
            &check(100.0),
        )
        .await
        .unwrap();
    assert!(matches!(out, RecordCloseoutDeliveryOutcome::LeaseExpired));

    seed_order(
        &pool,
        5,
        "root",
        2,
        "B",
        "FOCUS_PAUSED",
        Some("ada"),
        Some("ada:inst"),
        3,
        Some(9999.0),
    )
    .await;
    let out = repo
        .record_closeout_delivery(
            &delivery(5, "ada", "B"),
            &event("ada", "prover", "submitted", 100.0),
            &check(100.0),
        )
        .await
        .unwrap();
    assert!(matches!(
        out,
        RecordCloseoutDeliveryOutcome::LeaseStatusInvalid { .. }
    ));

    // Revoked epoch cannot backfill even if `complete` was published earlier.
    seed_order(&pool, 6, "root", 2, "B", "OPEN", None, None, 3, None).await;
    seed_ev(&pool, 60, 6, "ada", "ada:inst", 3, "complete").await;
    seed_ev(&pool, 61, 6, "host", "host", 3, "revoked").await;
    let out = repo
        .record_closeout_delivery(
            &delivery(6, "ada", "B"),
            &event("ada", "prover", "submitted", 100.0),
            &check(100.0),
        )
        .await
        .unwrap();
    assert!(matches!(out, RecordCloseoutDeliveryOutcome::AttemptRevoked));

    // Valid post-handoff backfill by ada (epoch 3) while bo now holds epoch 4.
    seed_order(
        &pool,
        7,
        "root",
        2,
        "B",
        "LEASED",
        Some("bo"),
        Some("bo:inst"),
        4,
        Some(9999.0),
    )
    .await;
    seed_ev(&pool, 70, 7, "ada", "ada:inst", 3, "handoff").await;
    seed_ev(&pool, 71, 7, "ada", "ada:inst", 3, "observation").await;
    let mut bf = delivery(7, "ada", "B");
    for (purpose, event_ids) in [
        ("new", vec![70]),
        ("recovered_handoff", vec![]),
        ("handover_recovery", vec![71]),
    ] {
        bf.attempt_purpose = purpose.into();
        bf.event_ids = event_ids;
        let outcome = repo
            .record_closeout_delivery(
                &bf,
                &event("ada", "prover", "submitted", 100.0),
                &check(100.0),
            )
            .await
            .unwrap();
        assert!(
            matches!(outcome, RecordCloseoutDeliveryOutcome::StaleEpoch { .. }),
            "{purpose}: {outcome:?}"
        );
    }
    bf.attempt_purpose = "recovered_handoff".into();
    bf.event_ids = vec![70];
    let out = repo
        .record_closeout_delivery(
            &bf,
            &event("ada", "prover", "submitted", 100.0),
            &check(100.0),
        )
        .await
        .unwrap();
    assert!(
        matches!(
            out,
            RecordCloseoutDeliveryOutcome::Stored { created: true, .. }
        ),
        "{out:?}"
    );

    // 5) Subtree node_scope allows `grand` under `root`, rejects `outside`.
    seed_order(
        &pool,
        8,
        "grand",
        2,
        "B",
        "LEASED",
        Some("ada"),
        Some("ada:inst"),
        3,
        Some(9999.0),
    )
    .await;
    seed_order(
        &pool,
        9,
        "outside",
        2,
        "B",
        "LEASED",
        Some("ada"),
        Some("ada:inst"),
        3,
        Some(9999.0),
    )
    .await;
    let scoped = CloseoutDeliveryAuthorityCheck {
        node_scope: vec!["root".into()],
        now: 100.0,
        viewer_privileged: false,
    };
    assert!(matches!(
        repo.record_closeout_delivery(
            &delivery(8, "ada", "B"),
            &event("ada", "prover", "submitted", 100.0),
            &scoped
        )
        .await
        .unwrap(),
        RecordCloseoutDeliveryOutcome::Stored { created: true, .. }
    ));
    assert!(matches!(
        repo.record_closeout_delivery(
            &delivery(9, "ada", "B"),
            &event("ada", "prover", "submitted", 100.0),
            &scoped
        )
        .await
        .unwrap(),
        RecordCloseoutDeliveryOutcome::NodeOutOfScope
    ));

    // 6) Concurrent `repair` + `disputed` with `expected_review_version = Some(0)`: only 1 succeeds, review_version becomes 1, events returned in same tx.
    let tr_ev_a = event("plan", "planner", "repair", 200.0);
    let tr_ev_b = event("plan", "planner", "disputed", 200.0);
    let (tr_a, tr_b) = tokio::join!(
        repo.transition_closeout_delivery(
            d1_id,
            3,
            Some(0),
            None,
            &["delivered_pending_review", "disputed"],
            "repair",
            &tr_ev_a,
        ),
        repo.transition_closeout_delivery(
            d1_id,
            3,
            Some(0),
            None,
            &["delivered_pending_review", "repair"],
            "disputed",
            &tr_ev_b,
        ),
    );
    let ok_tr = [&tr_a, &tr_b]
        .iter()
        .filter(|r| matches!(r, Ok(Some(_))))
        .count();
    let conf_tr = [&tr_a, &tr_b]
        .iter()
        .filter(|r| matches!(r, Err(DataError::Conflict(_))))
        .count();
    assert_eq!(ok_tr, 1, "{tr_a:?} {tr_b:?}");
    assert_eq!(conf_tr, 1);
    let (updated, events) = tr_a.ok().flatten().or_else(|| tr_b.ok().flatten()).unwrap();
    assert_eq!(updated.review_version, 1);
    assert_eq!(events.len(), 2);

    // 7) Append-only triggers block UPDATE, DELETE, TRUNCATE; FK ON DELETE RESTRICT blocks deleting parent delivery.
    assert!(
        sqlx::query("UPDATE research_closeout_delivery_events SET note = 'x'")
            .execute(pool.pool())
            .await
            .is_err()
    );
    assert!(sqlx::query("DELETE FROM research_closeout_delivery_events")
        .execute(pool.pool())
        .await
        .is_err());
    assert!(sqlx::query("TRUNCATE research_closeout_delivery_events")
        .execute(pool.pool())
        .await
        .is_err());
    assert!(
        sqlx::query("DELETE FROM research_closeout_deliveries WHERE delivery_id = $1")
            .bind(d1_id)
            .execute(pool.pool())
            .await
            .is_err()
    );

    // 8) Keyset pagination over >200 rows.
    for i in 100..=305_i64 {
        let dir = "P";
        sqlx::query(
            "INSERT INTO research_closeout_deliveries \
             (project_id,task_id,target_version,direction,direction_sha256,input_fingerprint,\
              attempt_purpose,work_id,member_id,instance_id,epoch,event_ids,status,review_version,created_at,updated_at) \
             VALUES ('p_page','t_page',1,$1,$2,$3,'new',$4,'ada','ada:inst',1,'[]','delivered_pending_review',0,1,1)",
        )
        .bind(dir)
        .bind(direction_sha256(dir))
        .bind(format!("fp-{i}"))
        .bind(i)
        .execute(pool.pool())
        .await
        .unwrap();
    }
    let page1 = repo
        .list_closeout_deliveries("p_page", "t_page", None, 0, 200)
        .await
        .unwrap();
    assert_eq!(page1.deliveries.len(), 200);
    assert!(page1.has_more);
    let cursor = page1.next_after_delivery_id.expect("cursor");
    assert_eq!(cursor, page1.deliveries.last().unwrap().delivery_id);
    let page2 = repo
        .list_closeout_deliveries("p_page", "t_page", None, cursor, 200)
        .await
        .unwrap();
    assert_eq!(page2.deliveries.len(), 6);
    assert!(!page2.has_more);
    assert_eq!(page2.next_after_delivery_id, None);

    pool.close().await;
    drop_schema(&dsn, &schema).await;
}

#[tokio::test]
async fn postgres_legacy_0013_upgrades_to_0014_and_rolls_back_cleanly() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let schema = fresh_schema("upg");
    let cfg = PgPoolConfig::new(&dsn).with_schema(&schema);
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();
    admin.close().await;

    let pool = PgPoolHandle::connect(&cfg).await.unwrap();
    let full_bundle = pm_data::load_schema_bundle().unwrap();
    let mut bundle_13 = full_bundle.clone();
    bundle_13.migrations.retain(|m| m.version <= 13);
    pm_data::apply_schema_migrations(&pool, &bundle_13, 1_700_000_000.0)
        .await
        .expect("apply up to 0013");

    // Seed rows matching staging under old 0013 (including one legacy attempt_purpose).
    let d1: i64 = sqlx::query_scalar(
        "INSERT INTO research_closeout_deliveries \
         (project_id,task_id,target_version,direction,input_fingerprint,attempt_purpose,\
          work_id,member_id,instance_id,epoch,event_ids,status,created_at,updated_at) \
         VALUES ('p','t',1,'Direction A','fp1','new',1,'ada','ada:1',1,'[10]'::jsonb,'delivered_pending_review',10,10) \
         RETURNING delivery_id",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO research_closeout_deliveries \
         (project_id,task_id,target_version,direction,input_fingerprint,attempt_purpose,\
          work_id,member_id,instance_id,epoch,event_ids,status,created_at,updated_at) \
         VALUES ('p','t',1,'方向B','fp2','legacy_smoke',2,'bo','bo:1',1,'[]'::jsonb,'delivered_pending_review',11,11)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO research_closeout_delivery_events \
         (delivery_id,actor_member,actor_role,action,note,created_at) \
         VALUES ($1,'ada','prover','submitted','',10)",
    )
    .bind(d1)
    .execute(pool.pool())
    .await
    .unwrap();

    // Apply bundle up to 0014 (runs 0014 only; 0013 checksum matches byte-for-byte).
    let mut bundle_14 = full_bundle.clone();
    bundle_14.migrations.retain(|m| m.version <= 14);
    let report = pm_data::apply_schema_migrations(&pool, &bundle_14, 1_700_000_100.0)
        .await
        .expect("upgrade 0013 -> 0014");
    assert_eq!(report.applied_versions, vec![14]);

    // Verify both rows preserved and direction_sha256 backfilled accurately.
    let sha_a: String = sqlx::query_scalar(
        "SELECT direction_sha256 FROM research_closeout_deliveries WHERE work_id = 1",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(sha_a, direction_sha256("Direction A"));
    let sha_b: String = sqlx::query_scalar(
        "SELECT direction_sha256 FROM research_closeout_deliveries WHERE work_id = 2",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(sha_b, direction_sha256("方向B"));

    // New row with bogus attempt_purpose is rejected even though legacy row survived.
    assert!(sqlx::query(
        "INSERT INTO research_closeout_deliveries \
         (project_id,task_id,target_version,direction,direction_sha256,input_fingerprint,attempt_purpose,\
          work_id,member_id,instance_id,epoch,event_ids,status,review_version,created_at,updated_at) \
         VALUES ('p','t',1,'C',$1,'fp3','bogus',3,'ada','ada:1',1,'[]'::jsonb,'delivered_pending_review',0,12,12)",
    )
    .bind(direction_sha256("C"))
    .execute(pool.pool())
    .await
    .is_err());

    // Long direction (>3000B) succeeds after old B-tree index is dropped.
    let long_dir = "L".repeat(3500);
    sqlx::query(
        "INSERT INTO research_closeout_deliveries \
         (project_id,task_id,target_version,direction,direction_sha256,input_fingerprint,attempt_purpose,\
          work_id,member_id,instance_id,epoch,event_ids,status,review_version,created_at,updated_at) \
         VALUES ('p','t',1,$1,$2,'fp4','new',4,'ada','ada:1',1,'[]'::jsonb,'delivered_pending_review',0,13,13)",
    )
    .bind(&long_dir)
    .bind(direction_sha256(&long_dir))
    .execute(pool.pool())
    .await
    .expect("long direction fits");

    // Export + documented rollback leaves bundle_12 valid with zero leftover objects.
    let exported: String = sqlx::query_scalar(
        "SELECT coalesce(json_agg(t ORDER BY delivery_id), '[]'::json)::text FROM research_closeout_deliveries t",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    let exported_val: serde_json::Value = serde_json::from_str(&exported).unwrap();
    assert_eq!(exported_val.as_array().unwrap().len(), 3);

    for stmt in [
        "DROP TRIGGER IF EXISTS research_closeout_delivery_events_append_only_trigger ON research_closeout_delivery_events",
        "DROP TRIGGER IF EXISTS research_closeout_delivery_events_no_truncate_trigger ON research_closeout_delivery_events",
        "DROP FUNCTION IF EXISTS research_closeout_delivery_events_append_only()",
        "DROP FUNCTION IF EXISTS research_closeout_delivery_events_no_truncate()",
        "DROP TABLE IF EXISTS research_closeout_delivery_events",
        "DROP TABLE IF EXISTS research_closeout_deliveries",
        "DELETE FROM schema_migrations WHERE version IN (13, 14)",
    ] {
        sqlx::query(stmt).execute(pool.pool()).await.expect("rollback stmt");
    }
    let mut bundle_12 = full_bundle.clone();
    bundle_12.migrations.retain(|m| m.version <= 12);
    let rb = pm_data::apply_schema_migrations(&pool, &bundle_12, 1_700_000_200.0)
        .await
        .expect("bundle_12 valid after rollback");
    assert!(rb.applied_versions.is_empty());

    pool.close().await;
    drop_schema(&dsn, &schema).await;
}

async fn setup(dsn: &str) -> (String, PgPoolHandle, PgRepositories) {
    let schema = fresh_schema("review");
    let cfg = PgPoolConfig::new(dsn).with_schema(&schema);
    bootstrap::migrate(&cfg).await;
    let pool = PgPoolHandle::connect(&cfg).await.expect("connect");
    seed_base(&pool).await;
    let repo = PgRepositories::new(pool.clone());
    (schema, pool, repo)
}

async fn submit(
    pool: &PgPoolHandle,
    repo: &PgRepositories,
    id: i64,
) -> RecordCloseoutDeliveryOutcome {
    seed_order(
        pool,
        id,
        "root",
        2,
        "A",
        "LEASED",
        Some("ada"),
        Some("ada:inst"),
        3,
        Some(9999.0),
    )
    .await;
    seed_ev(pool, 10 * id, id, "ada", "ada:inst", 3, "observation").await;
    seed_ev(pool, 10 * id + 1, id, "ada", "ada:inst", 3, "complete").await;
    let mut rec = delivery(id as u64, "ada", "A");
    rec.event_ids = vec![(10 * id) as u64, (10 * id + 1) as u64];
    rec.input_fingerprint = "same".into();
    repo.record_closeout_delivery(
        &rec,
        &event("ada", "prover", "submitted", 100.0),
        &check(100.0),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn reject_stale_node() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let (schema, pool, repo) = setup(&dsn).await;
    sqlx::query("UPDATE nodes SET version=3 WHERE node_id='root'")
        .execute(pool.pool())
        .await
        .unwrap();
    let out = submit(&pool, &repo, 1).await;
    for (id, change) in [
        (
            2,
            "UPDATE nodes SET version=2, status='VERIFIED' WHERE node_id='root'",
        ),
        (3, "UPDATE nodes SET status='PRUNED' WHERE node_id='root'"),
        (4, "UPDATE nodes SET status='OPEN' WHERE node_id='root'"),
    ] {
        sqlx::query(change).execute(pool.pool()).await.unwrap();
        if id == 4 {
            sqlx::query("UPDATE exploration_settings SET enabled=0 WHERE task_id='t'")
                .execute(pool.pool())
                .await
                .unwrap();
        }
        assert!(matches!(submit(&pool, &repo, id).await,
            RecordCloseoutDeliveryOutcome::LeaseStatusInvalid {status} if status == "SUPERSEDED"));
    }
    drop_schema(&dsn, &schema).await;
    assert!(
        matches!(
            out,
            RecordCloseoutDeliveryOutcome::StaleVersion { current_version: 3 }
        ),
        "v3 node accepted a v2 work order"
    );
}

#[tokio::test]
async fn prevent_two_accepted_new_deliveries() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let (schema, pool, repo) = setup(&dsn).await;
    let first = disputed_delivery(&pool, &repo).await;
    let RecordCloseoutDeliveryOutcome::Stored {
        delivery: second, ..
    } = submit(&pool, &repo, 2).await
    else {
        panic!("second receipt missing")
    };
    repo.transition_closeout_delivery(
        second.delivery_id,
        3,
        Some(0),
        None,
        &["delivered_pending_review"],
        "accepted",
        &event("plan", "planner", "accepted", 300.0),
    )
    .await
    .unwrap()
    .unwrap();
    let restored = repo
        .transition_closeout_delivery(
            first.delivery_id,
            3,
            Some(1),
            None,
            &["disputed"],
            "accepted",
            &event("plan", "planner", "accepted", 400.0),
        )
        .await;
    drop_schema(&dsn, &schema).await;
    assert!(
        matches!(restored, Err(DataError::Conflict(_))),
        "{restored:?}"
    );
}

async fn disputed_delivery(pool: &PgPoolHandle, repo: &PgRepositories) -> CloseoutDeliveryRecord {
    let RecordCloseoutDeliveryOutcome::Stored {
        delivery: first, ..
    } = submit(pool, repo, 1).await
    else {
        panic!("first receipt missing")
    };
    repo.transition_closeout_delivery(
        first.delivery_id,
        3,
        Some(0),
        None,
        &["delivered_pending_review"],
        "disputed",
        &event("plan", "planner", "disputed", 200.0),
    )
    .await
    .unwrap()
    .unwrap();
    first
}

#[tokio::test]
async fn disputed_acceptance_races_new_submission() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let (schema, pool, repo) = setup(&dsn).await;
    let first = disputed_delivery(&pool, &repo).await;
    let accept = event("plan", "planner", "accepted", 400.0);
    let (competing, restored) = tokio::join!(
        submit(&pool, &repo, 2),
        repo.transition_closeout_delivery(
            first.delivery_id,
            3,
            Some(1),
            None,
            &["disputed"],
            "accepted",
            &accept
        ),
    );
    drop_schema(&dsn, &schema).await;
    assert!(
        matches!(
            (&competing, &restored),
            (
                RecordCloseoutDeliveryOutcome::Stored { created: true, .. },
                Err(DataError::Conflict(_))
            ) | (
                RecordCloseoutDeliveryOutcome::DuplicateBlocked { .. },
                Ok(Some(_))
            )
        ),
        "{competing:?} {restored:?}"
    );
}
