//! #725 B-batch E1 (#826, #833 §2.7): real PostgreSQL 16 integration tests for
//! the E1-B extended closeout ledger (migration `0015`):
//!   * `supersedes_delivery_id` validation inside `record_closeout_delivery`
//!   * reviewer assignments & pending review queue
//!   * append-only contribution receipts + reversal + trigger guards (separate
//!     from `internal_score_events`)
//!   * atomic 2-instance aux `claim` CAS (single winner), stale-epoch rejection,
//!     and expired-lease reclaim + append-only `research_aux_events`
//!   * project subscriptions
//!   * persistent inbox dedup, cursor pagination, ack, and deadline escalation
//!   * `ReactivationSuggestion` idempotent upsert, shard merge, conflict, query
//!   * cross-task summary aggregation
//!   * `0014 -> 0015` upgrade & clean rollback preserving `0014` rows.

use pm_data::{
    DataError, PgPoolConfig, PgPoolHandle, PgRepositories, ResearchCloseoutExtendedRepository,
    ResearchCloseoutRepository,
};
use pm_domain::research_closeout::{
    direction_sha256, CloseoutDeliveryAuthorityCheck, CloseoutDeliveryEventRecord,
    CloseoutDeliveryRecord, RecordCloseoutDeliveryOutcome,
};
use pm_domain::research_closeout_ext::{
    AuxTaskRecord, CancelAuxTaskOutcome, ContributionReceiptRecord, InboxEventInput,
    UpsertReactivationOutcome,
};
use pm_domain::research_reuse::{AffectedResearchRoute, ReactivationSuggestion, ToolkitChangeKind};
use serde_json::json;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn test_dsn() -> Option<String> {
    let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    match std::env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => Some(dsn),
        _ if required => panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"),
        _ => None,
    }
}

fn fresh_schema(tag: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!(
        "pm_co_ext_{tag}_{}_{}_{}",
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

fn sample_delivery(
    work_id: u64,
    member: &str,
    dir: &str,
    purpose: &str,
    sup: Option<i64>,
) -> CloseoutDeliveryRecord {
    CloseoutDeliveryRecord {
        delivery_id: 0,
        project_id: "p".into(),
        task_id: "t".into(),
        target_version: 1,
        direction: dir.into(),
        direction_sha256: direction_sha256(dir),
        input_fingerprint: format!("fp-{work_id}"),
        attempt_purpose: purpose.into(),
        work_id,
        member_id: member.into(),
        instance_id: format!("{member}:1"),
        epoch: 1,
        event_ids: vec![],
        status: "delivered_pending_review".into(),
        review_version: 0,
        supersedes_delivery_id: sup,
        created_at: 100.0,
        updated_at: 100.0,
    }
}

#[tokio::test]
async fn postgres_e1b_extended_ledger_concurrency_and_invariants() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let schema = fresh_schema("main");
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();
    admin.close().await;

    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    let bundle = pm_data::load_schema_bundle().unwrap();
    pm_data::apply_schema_migrations(&pool, &bundle, 1_700_000_000.0)
        .await
        .expect("apply migrations");

    // Seed minimal task/node/exploration rows for 3 work orders.
    for stmt in [
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,co_planners,tags,merged_source) \
         VALUES ('t','Demo','True','[\"Mathlib\"]','lean','owner','[]','[]','')",
        "INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports) \
         VALUES ('t','n1',NULL,'OPEN','True','[]')",
        "INSERT INTO exploration_settings(task_id,enabled,max_active,draft_limit) VALUES ('t',1,10,5)",
    ] {
        sqlx::query(stmt).execute(pool.pool()).await.unwrap();
    }
    for (wid, op, dir) in [(1i64, "ada", "D1"), (2i64, "ada", "D1"), (3i64, "bo", "D1")] {
        sqlx::query(
            "INSERT INTO explorations \
             (work_id,task_id,node_id,version,direction,delegated_by,planner_agent,operations,\
              minutes,token_budget,status,operator,agent,epoch,expires_at,created_at) \
             VALUES ($1,'t','n1',1,$2,'pl','pl','[]',30,1000,'LEASED',$3,$4,1,9999,1)",
        )
        .bind(wid)
        .bind(dir)
        .bind(op)
        .bind(format!("{op}:1"))
        .execute(pool.pool())
        .await
        .unwrap();
    }

    let repo = PgRepositories::new(pool.clone());
    let ev = CloseoutDeliveryEventRecord {
        event_id: 0,
        delivery_id: 0,
        actor_member: "ada".into(),
        actor_role: "prover".into(),
        action: "submitted".into(),
        note: String::new(),
        created_at: 100.0,
    };
    let chk = CloseoutDeliveryAuthorityCheck {
        node_scope: vec![],
        now: 100.0,
        viewer_privileged: false,
    };

    // 1) supersedes_delivery_id validation
    let d1 = match repo
        .record_closeout_delivery(&sample_delivery(1, "ada", "D1", "new", None), &ev, &chk)
        .await
        .unwrap()
    {
        RecordCloseoutDeliveryOutcome::Stored { delivery, .. } => delivery,
        other => panic!("unexpected: {other:?}"),
    };
    // Pending delivery cannot be superseded.
    let bad = repo
        .record_closeout_delivery(
            &sample_delivery(2, "ada", "D1", "repair", Some(d1.delivery_id)),
            &ev,
            &chk,
        )
        .await
        .unwrap();
    assert!(matches!(
        bad,
        RecordCloseoutDeliveryOutcome::InvalidSupersedes { .. }
    ));

    // Assign Bo, verify queue, transition d1 -> repair.
    let (asgn, created) = repo
        .assign_reviewer(d1.delivery_id, "bo", "plan", 101.0)
        .await
        .unwrap();
    assert!(created);
    assert_eq!(asgn.status, "assigned");
    assert!(repo
        .is_assigned_reviewer(d1.delivery_id, "bo")
        .await
        .unwrap());
    let queue = repo.list_review_queue("bo", 10).await.unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].delivery.delivery_id, d1.delivery_id);

    let repair_ev = CloseoutDeliveryEventRecord {
        event_id: 0,
        delivery_id: d1.delivery_id,
        actor_member: "bo".into(),
        actor_role: "prover".into(),
        action: "repair".into(),
        note: "fix".into(),
        created_at: 102.0,
    };
    repo.transition_closeout_delivery(
        d1.delivery_id,
        1,
        Some(0),
        None,
        &["delivered_pending_review"],
        "repair",
        &repair_ev,
    )
    .await
    .unwrap();
    assert!(!repo
        .complete_reviewer_assignment(d1.delivery_id, "bo", 102.0)
        .await
        .unwrap());
    assert!(!repo
        .is_assigned_reviewer(d1.delivery_id, "bo")
        .await
        .unwrap());

    // Another member cannot supersede Ada's repair delivery.
    let bo_ev = CloseoutDeliveryEventRecord {
        actor_member: "bo".into(),
        ..ev.clone()
    };
    let bad_owner = repo
        .record_closeout_delivery(
            &sample_delivery(3, "bo", "D1", "repair", Some(d1.delivery_id)),
            &bo_ev,
            &chk,
        )
        .await
        .unwrap();
    assert!(matches!(
        bad_owner,
        RecordCloseoutDeliveryOutcome::InvalidSupersedes { .. }
    ));

    // Ada can supersede her own repair delivery.
    let d2 = match repo
        .record_closeout_delivery(
            &sample_delivery(2, "ada", "D1", "repair", Some(d1.delivery_id)),
            &ev,
            &chk,
        )
        .await
        .unwrap()
    {
        RecordCloseoutDeliveryOutcome::Stored { delivery, .. } => delivery,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(d2.supersedes_delivery_id, Some(d1.delivery_id));

    // 2) Contribution receipts: append-only, reversal, separate from internal_score_events.
    let rec = ContributionReceiptRecord {
        receipt_id: "rcr-1".into(),
        project_id: "p".into(),
        task_id: "t".into(),
        delivery_id: Some(d2.delivery_id),
        member_id: "ada".into(),
        kind: "delivery_accepted".into(),
        units: 3,
        note: "nice".into(),
        reversal_of: None,
        idempotency_key: "ik-1".into(),
        issued_by: "plan".into(),
        created_at: 200.0,
    };
    let (_, is_new) = repo.issue_contribution_receipt(&rec).await.unwrap();
    assert!(is_new);
    let (_, is_new2) = repo.issue_contribution_receipt(&rec).await.unwrap();
    assert!(!is_new2);
    // Append-only trigger blocks UPDATE/DELETE/TRUNCATE.
    assert!(
        sqlx::query("UPDATE research_contribution_receipts SET units = 99")
            .execute(pool.pool())
            .await
            .is_err()
    );
    assert!(sqlx::query("DELETE FROM research_contribution_receipts")
        .execute(pool.pool())
        .await
        .is_err());
    assert!(sqlx::query("TRUNCATE research_contribution_receipts")
        .execute(pool.pool())
        .await
        .is_err());
    // Wrong-amount reversal rejected by trigger.
    assert!(sqlx::query(
        "INSERT INTO research_contribution_receipts \
         (receipt_id,project_id,task_id,member_id,kind,units,reversal_of,idempotency_key,issued_by,created_at) \
         VALUES ('rcr-bad','p','t','ada','reversal',-1,'rcr-1','ik-bad','plan',201)",
    )
    .execute(pool.pool())
    .await
    .is_err());
    // Valid reversal succeeds once; second reversal with new idempotency key fails.
    let (rev, rev_new) = repo
        .reverse_contribution_receipt("rcr-1", "rcr-rev-1", "ik-rev-1", "oops", "plan", 201.0)
        .await
        .unwrap();
    assert!(rev_new);
    assert_eq!(rev.units, -3);
    let dup_rev = repo
        .reverse_contribution_receipt("rcr-1", "rcr-rev-2", "ik-rev-2", "again", "plan", 202.0)
        .await;
    assert!(matches!(dup_rev, Err(DataError::Conflict(_))));
    let score_cnt: i64 = sqlx::query_scalar("SELECT count(*) FROM internal_score_events")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(score_cnt, 0);

    // 3) Atomic 2-instance aux claim CAS (single winner) + stale epoch + expiry reclaim.
    let aux = AuxTaskRecord {
        aux_id: "aux-1".into(),
        project_id: "p".into(),
        task_id: "t".into(),
        kind: "verify_note".into(),
        input_snapshot: "snap".into(),
        state: "open".into(),
        created_by: "plan".into(),
        lease_member: None,
        lease_instance: None,
        lease_epoch: 0,
        lease_expires_at: None,
        result: None,
        handoff_note: None,
        reviewer_member: None,
        created_at: 300.0,
        updated_at: 300.0,
    };
    repo.create_aux_task(&aux).await.unwrap();
    let (c1, c2) = tokio::join!(
        repo.claim_aux_task("aux-1", "ada", "ada:1", 60, 301.0),
        repo.claim_aux_task("aux-1", "bo", "bo:1", 60, 301.0),
    );
    let winner = match (c1, c2) {
        (Ok(w), Err(DataError::Conflict(_))) | (Err(DataError::Conflict(_)), Ok(w)) => w,
        other => panic!("expected exactly 1 CAS winner, got {other:?}"),
    };
    assert_eq!(winner.lease_epoch, 1);
    let w_mem = winner.lease_member.clone().unwrap();
    let w_inst = winner.lease_instance.clone().unwrap();
    // Stale epoch rejected.
    assert!(repo
        .renew_aux_task("aux-1", &w_mem, &w_inst, 99, 60, 310.0)
        .await
        .is_err());
    // Expired lease reclaim advances epoch to 2.
    let reclaimed = repo
        .claim_aux_task("aux-1", "bo", "bo:2", 60, 400.0)
        .await
        .unwrap();
    assert_eq!(reclaimed.lease_epoch, 2);
    // Append-only aux events.
    assert!(sqlx::query("DELETE FROM research_aux_events")
        .execute(pool.pool())
        .await
        .is_err());

    // 4) Subscriptions & Inbox dedup / pagination / ack / escalate.
    assert!(repo.subscribe_project("p", "ada", 500.0).await.unwrap().1);
    assert!(!repo.subscribe_project("p", "ada", 501.0).await.unwrap().1);
    assert_eq!(repo.list_subscriptions("ada").await.unwrap().len(), 1);

    let events = vec![
        InboxEventInput {
            event_id: 10,
            work_id: Some(1),
            kind: "observation".into(),
            payload: json!({"k": "v"}),
            due_at: Some(600.0),
        },
        InboxEventInput {
            event_id: 11,
            work_id: Some(2),
            kind: "handoff".into(),
            payload: json!({}),
            due_at: Some(550.0),
        },
    ];
    assert_eq!(
        repo.ingest_inbox_items("p", "t", "ada", "ada:1", &events, 500.0)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        repo.ingest_inbox_items("p", "t", "ada", "ada:1", &events, 501.0)
            .await
            .unwrap(),
        0
    );
    let p1 = repo.list_inbox_items("ada", "ada:1", 0, 1).await.unwrap();
    assert_eq!(p1.items.len(), 1);
    assert!(p1.has_more);
    let p2 = repo
        .list_inbox_items("ada", "ada:1", p1.next_after_inbox_id.unwrap(), 10)
        .await
        .unwrap();
    assert_eq!(p2.items.len(), 1);
    assert!(!p2.has_more);
    // Escalate due item (event 11 at 550.0 <= 560.0); acking escalated item returns false.
    assert_eq!(
        repo.escalate_inbox_items(Some("ada"), None, 560.0)
            .await
            .unwrap(),
        1
    );
    assert!(!repo
        .ack_inbox_item(p2.items[0].inbox_id, "ada", "ada:1", "acked", 561.0)
        .await
        .unwrap());
    assert!(repo
        .ack_inbox_item(p1.items[0].inbox_id, "ada", "ada:1", "acked", 561.0)
        .await
        .unwrap());

    // 5) ReactivationSuggestion upsert, shard merge, conflict, query.
    let s1 = ReactivationSuggestion {
        schema_version: 1,
        suggestion_id: "sug-1".into(),
        event_id: "ev-1".into(),
        entry_id: "KitA".into(),
        module: "M.KitA".into(),
        change: ToolkitChangeKind::Updated,
        from_revision: "r1".into(),
        to_revision: Some("r2".into()),
        reason: "toolkit_updated".into(),
        requires_revalidation: true,
        affected_routes: vec![AffectedResearchRoute {
            project_id: "p".into(),
            task_id: "t".into(),
            target_version: 1,
            route_id: "rt-1".into(),
            pinned_revision: "r1".into(),
            matched_scopes: vec!["all_finite".into()],
            matched_declarations: vec![],
            evidence_ref: "ref-1".into(),
        }],
    };
    assert_eq!(
        repo.upsert_reactivation_suggestion(&s1, 700.0)
            .await
            .unwrap(),
        UpsertReactivationOutcome::Created
    );
    assert_eq!(
        repo.upsert_reactivation_suggestion(&s1, 701.0)
            .await
            .unwrap(),
        UpsertReactivationOutcome::Unchanged
    );
    let mut s1_shard = s1.clone();
    s1_shard.affected_routes[0].route_id = "rt-2".into();
    assert_eq!(
        repo.upsert_reactivation_suggestion(&s1_shard, 702.0)
            .await
            .unwrap(),
        UpsertReactivationOutcome::Merged { added_routes: 1 }
    );
    let mut s1_conflict = s1.clone();
    s1_conflict.to_revision = Some("r999".into());
    assert_eq!(
        repo.upsert_reactivation_suggestion(&s1_conflict, 703.0)
            .await
            .unwrap(),
        UpsertReactivationOutcome::MetadataConflict
    );
    let listed = repo
        .list_reactivation_suggestions("p", "t", Some(1), 10)
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].affected_routes.len(), 2);

    // 6) Summary
    let summary = repo
        .summarize_closeout_tasks(&[("p".into(), "t".into())], Some("ada"), Some("ada"))
        .await
        .unwrap();
    assert_eq!(summary[0].deliveries_repair, 1);
    assert_eq!(summary[0].deliveries_pending, 1);
    assert_eq!(summary[0].aux_claimed, 1);
    assert_eq!(summary[0].reactivation_suggestions, 1);

    pool.close().await;
    drop_schema(&dsn, &schema).await;
}

#[tokio::test]
async fn postgres_0014_upgrades_to_0015_and_rolls_back_cleanly() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let schema = fresh_schema("upg15");
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();
    admin.close().await;

    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    let full = pm_data::load_schema_bundle().unwrap();
    let mut bundle_14 = full.clone();
    bundle_14.migrations.retain(|m| m.version <= 14);
    pm_data::apply_schema_migrations(&pool, &bundle_14, 1_700_000_000.0)
        .await
        .unwrap();

    // Seed an existing 0014 delivery row.
    sqlx::query(
        "INSERT INTO research_closeout_deliveries \
         (project_id,task_id,target_version,direction,direction_sha256,input_fingerprint,attempt_purpose,\
          work_id,member_id,instance_id,epoch,event_ids,status,review_version,created_at,updated_at) \
         VALUES ('p','t',1,'A',$1,'fp','new',1,'ada','ada:1',1,'[]'::jsonb,'delivered_pending_review',0,10,10)",
    )
    .bind(direction_sha256("A"))
    .execute(pool.pool())
    .await
    .unwrap();

    let rep = pm_data::apply_schema_migrations(&pool, &full, 1_700_000_100.0)
        .await
        .unwrap();
    assert_eq!(rep.applied_versions, vec![15]);

    for stmt in [
        "DROP TRIGGER IF EXISTS research_contribution_receipts_append_only_trigger ON research_contribution_receipts",
        "DROP TRIGGER IF EXISTS research_contribution_receipts_no_truncate_trigger ON research_contribution_receipts",
        "DROP FUNCTION IF EXISTS research_contribution_receipts_append_only()",
        "DROP FUNCTION IF EXISTS research_contribution_receipts_no_truncate()",
        "DROP TRIGGER IF EXISTS research_aux_events_append_only_trigger ON research_aux_events",
        "DROP TRIGGER IF EXISTS research_aux_events_no_truncate_trigger ON research_aux_events",
        "DROP FUNCTION IF EXISTS research_aux_events_append_only()",
        "DROP FUNCTION IF EXISTS research_aux_events_no_truncate()",
        "DROP TABLE IF EXISTS research_reactivation_routes",
        "DROP TABLE IF EXISTS research_reactivation_suggestions",
        "DROP TABLE IF EXISTS research_inbox_items",
        "DROP TABLE IF EXISTS research_project_subscriptions",
        "DROP TABLE IF EXISTS research_aux_events",
        "DROP TABLE IF EXISTS research_aux_tasks",
        "DROP TABLE IF EXISTS research_contribution_receipts",
        "DROP TABLE IF EXISTS research_closeout_review_assignments",
        "DELETE FROM schema_migrations WHERE version = 15",
    ] {
        sqlx::query(stmt).execute(pool.pool()).await.unwrap();
    }

    let check = pm_data::apply_schema_migrations(&pool, &bundle_14, 1_700_000_200.0)
        .await
        .unwrap();
    assert!(check.applied_versions.is_empty());
    let preserved: i64 = sqlx::query_scalar("SELECT count(*) FROM research_closeout_deliveries")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(preserved, 1);

    pool.close().await;
    drop_schema(&dsn, &schema).await;
}

#[tokio::test]
async fn postgres_e1b_assignment_cleanup_and_aux_cancel_fence() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let schema = fresh_schema("fence");
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();
    admin.close().await;

    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    let bundle = pm_data::load_schema_bundle().unwrap();
    pm_data::apply_schema_migrations(&pool, &bundle, 1_700_000_000.0)
        .await
        .expect("apply migrations");

    for stmt in [
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,co_planners,tags,merged_source) \
         VALUES ('t','Demo','True','[\"Mathlib\"]','lean','owner','[]','[]','')",
        "INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports) \
         VALUES ('t','n1',NULL,'OPEN','True','[]')",
        "INSERT INTO exploration_settings(task_id,enabled,max_active,draft_limit) VALUES ('t',1,10,5)",
    ] {
        sqlx::query(stmt).execute(pool.pool()).await.unwrap();
    }
    for (wid, dir) in [(1i64, "D1"), (2i64, "D2"), (3i64, "D3")] {
        sqlx::query(
            "INSERT INTO explorations \
             (work_id,task_id,node_id,version,direction,delegated_by,planner_agent,operations,\
              minutes,token_budget,status,operator,agent,epoch,expires_at,created_at) \
             VALUES ($1,'t','n1',1,$2,'pl','pl','[]',30,1000,'LEASED','ada','ada:1',1,9999,1)",
        )
        .bind(wid)
        .bind(dir)
        .execute(pool.pool())
        .await
        .unwrap();
    }

    let repo = PgRepositories::new(pool.clone());
    let ev = CloseoutDeliveryEventRecord {
        event_id: 0,
        delivery_id: 0,
        actor_member: "ada".into(),
        actor_role: "prover".into(),
        action: "submitted".into(),
        note: String::new(),
        created_at: 100.0,
    };
    let chk = CloseoutDeliveryAuthorityCheck {
        node_scope: vec![],
        now: 100.0,
        viewer_privileged: false,
    };
    let mut ids = Vec::new();
    for (wid, dir) in [(1u64, "D1"), (2u64, "D2"), (3u64, "D3")] {
        let rec = match repo
            .record_closeout_delivery(&sample_delivery(wid, "ada", dir, "new", None), &ev, &chk)
            .await
            .unwrap()
        {
            RecordCloseoutDeliveryOutcome::Stored { delivery, .. } => delivery,
            other => panic!("unexpected: {other:?}"),
        };
        ids.push(rec.delivery_id);
    }
    let (d1, d2, d3) = (ids[0], ids[1], ids[2]);

    // Planner accepts d1 while Bo and Cy are both assigned -> both cleared.
    repo.assign_reviewer(d1, "bo", "plan", 101.0).await.unwrap();
    repo.assign_reviewer(d1, "cy", "plan", 101.0).await.unwrap();
    repo.transition_closeout_delivery(
        d1,
        1,
        Some(0),
        None,
        &["delivered_pending_review"],
        "accepted",
        &CloseoutDeliveryEventRecord {
            delivery_id: d1,
            actor_member: "plan".into(),
            actor_role: "planner".into(),
            action: "accepted".into(),
            ..ev.clone()
        },
    )
    .await
    .unwrap();
    assert!(!repo.is_assigned_reviewer(d1, "bo").await.unwrap());
    assert!(!repo.is_assigned_reviewer(d1, "cy").await.unwrap());

    // Ada retracts d2 while Bo is assigned -> Bo cleared.
    repo.assign_reviewer(d2, "bo", "plan", 101.0).await.unwrap();
    repo.transition_closeout_delivery(
        d2,
        1,
        Some(0),
        None,
        &["delivered_pending_review"],
        "retracted",
        &CloseoutDeliveryEventRecord {
            delivery_id: d2,
            actor_member: "ada".into(),
            actor_role: "prover".into(),
            action: "retracted".into(),
            ..ev.clone()
        },
    )
    .await
    .unwrap();
    assert!(!repo.is_assigned_reviewer(d2, "bo").await.unwrap());

    // Defensive filter: a stale 'assigned' row pointing at an already-terminal
    // delivery is excluded from both list_review_queue and summarize_closeout_tasks.
    repo.assign_reviewer(d3, "bo", "plan", 101.0).await.unwrap();
    sqlx::query("UPDATE research_closeout_deliveries SET status = 'accepted' WHERE delivery_id = $1")
        .bind(d3)
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(repo.list_review_queue("bo", 10).await.unwrap().is_empty());
    let summary = repo
        .summarize_closeout_tasks(&[("p".into(), "t".into())], None, Some("bo"))
        .await
        .unwrap();
    assert_eq!(summary[0].pending_reviews, 0);

    // Aux cancel transactional fence: expired holder and superseded holder rejected.
    let aux = AuxTaskRecord {
        aux_id: "aux-fence".into(),
        project_id: "p".into(),
        task_id: "t".into(),
        kind: "verify_note".into(),
        input_snapshot: "snap".into(),
        state: "open".into(),
        created_by: "plan".into(),
        lease_member: None,
        lease_instance: None,
        lease_epoch: 0,
        lease_expires_at: None,
        result: None,
        handoff_note: None,
        reviewer_member: None,
        created_at: 200.0,
        updated_at: 200.0,
    };
    repo.create_aux_task(&aux).await.unwrap();
    repo.claim_aux_task("aux-fence", "ada", "ada:1", 60, 201.0)
        .await
        .unwrap();
    assert_eq!(
        repo.cancel_aux_task("aux-fence", "ada", false, "expired", 300.0)
            .await
            .unwrap(),
        CancelAuxTaskOutcome::Forbidden
    );
    repo.claim_aux_task("aux-fence", "bo", "bo:1", 60, 300.0)
        .await
        .unwrap();
    assert_eq!(
        repo.cancel_aux_task("aux-fence", "ada", false, "stale", 310.0)
            .await
            .unwrap(),
        CancelAuxTaskOutcome::Forbidden
    );
    let still = repo.get_aux_task("aux-fence").await.unwrap().unwrap();
    assert_eq!(still.state, "claimed");
    assert_eq!(still.lease_member.as_deref(), Some("bo"));

    let cancelled = repo
        .cancel_aux_task("aux-fence", "bo", false, "done", 310.0)
        .await
        .unwrap();
    assert!(matches!(cancelled, CancelAuxTaskOutcome::Cancelled(_)));
    assert_eq!(
        repo.cancel_aux_task("aux-fence", "plan", true, "again", 311.0)
            .await
            .unwrap(),
        CancelAuxTaskOutcome::InvalidState
    );

    pool.close().await;
    drop_schema(&dsn, &schema).await;
}
