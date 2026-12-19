//! #725 B-batch E1 (#826, #833): service-layer tests covering authorization,
//! uniform 404 anti-oracle isolation, self-review refusal, dispute resolution,
//! hidden disabled bindings, input validation, secret rejection in notes,
//! instance ownership, long directions, backfill, and dedup redaction.

#[path = "common/pg.rs"]
mod pg;

use pg::PgTestDb;
use pm_data::{PgPoolHandle, PgRepositories};
use pm_domain::research_closeout::{
    direction_sha256, CloseoutDeliveryBlockerQuery, CloseoutDeliveryDecision,
    CloseoutDeliveryListQuery, CloseoutDeliverySubmission,
};
use pm_domain::DomainError;
use pm_service::auth::AuthContext;
use pm_service::research_closeout::ResearchCloseoutService;
use pm_service::research_projects::ResearchProjectCatalog;
use serde_json::json;
use std::sync::Arc;

fn member_auth(member: &str, role: &str) -> AuthContext {
    AuthContext {
        member_id: Some(member.into()),
        roles: [role.into()].into_iter().collect(),
        primary_role: Some(role.into()),
        ..Default::default()
    }
}

fn catalog(status: &str, enabled: bool) -> Arc<ResearchProjectCatalog> {
    Arc::new(
        ResearchProjectCatalog::from_json_str(
            &json!({
                "schema_version": 1,
                "projects": [{
                    "project_id": "p",
                    "display_name": "Pilot",
                    "status": status,
                    "version": "v1",
                    "summary": "s",
                    "directions": [{"id": "A", "label": "A", "description": "d"}],
                    "maintainers": [],
                    "cost_hint": "",
                    "acceptance": [],
                    "recent_results": [],
                    "task_bindings": [
                        {
                            "task_id": "t1",
                            "authorization_source": "approved",
                            "allowed_work_types": ["exploration"],
                            "max_concurrent": 2,
                            "enabled": enabled
                        }
                    ]
                }]
            })
            .to_string(),
        )
        .expect("catalog"),
    )
}

fn service(repo: &Arc<PgRepositories>) -> ResearchCloseoutService {
    ResearchCloseoutService::new(repo.clone(), catalog("active", true)).with_extended(repo.clone())
}

async fn seed_work(pool: &PgPoolHandle, work_id: u64, member: &str, direction: &str) {
    let wid = work_id as i64;
    let agent = format!("{member}:inst");
    sqlx::query(
        "INSERT INTO explorations(work_id,task_id,node_id,version,direction,delegated_by,\
         planner_agent,operations,minutes,token_budget,status,operator,agent,epoch,expires_at,created_at) \
         VALUES ($1,'t1','n1',1,$2,'pl','pl','[]',30,1000,'LEASED',$3,$4,1,9999.0,1)",
    )
    .bind(wid)
    .bind(direction)
    .bind(member)
    .bind(&agent)
    .execute(pool.pool())
    .await
    .unwrap();
    for ev_id in [wid * 10 + 1, wid * 10 + 2] {
        sqlx::query(
            "INSERT INTO exploration_events(event_id,work_id,operator,agent,epoch,kind,content,created_at) \
             VALUES ($1,$2,$3,$4,1,'observation','body',1)",
        )
        .bind(ev_id)
        .bind(wid)
        .bind(member)
        .bind(&agent)
        .execute(pool.pool())
        .await
        .unwrap();
    }
}

fn submission(work_id: u64, member: &str, direction: &str) -> CloseoutDeliverySubmission {
    CloseoutDeliverySubmission {
        project_id: "p".into(),
        task_id: "t1".into(),
        target_version: 1,
        direction: direction.into(),
        input_fingerprint: format!("fp-{work_id}"),
        attempt_purpose: "new".into(),
        work_id,
        instance_id: format!("{member}:inst"),
        epoch: 1,
        event_ids: vec![work_id * 10 + 2, work_id * 10 + 1],
        supersedes_delivery_id: None,
    }
}

#[tokio::test]
async fn decide_delivery_enforces_roles_uniform_404_and_dispute_resolution() {
    let Some(db) = PgTestDb::open("co_decide").await else {
        return;
    };
    db.seed_closeout_base().await;
    let repo = db.repo.clone();
    seed_work(&db.pool, 1, "ada", "A").await;
    seed_work(&db.pool, 2, "plan", "A").await;
    let svc = service(&repo);
    let ada = member_auth("ada", "prover");
    let bo = member_auth("bo", "prover");
    let plan = member_auth("plan", "planner");

    let created = svc
        .record_delivery(&ada, &submission(1, "ada", "A"), 100.0)
        .await
        .unwrap();
    let id = created["delivery"]["delivery_id"].as_i64().unwrap();
    assert_eq!(created["delivery"]["event_ids"], json!([11, 12]));
    assert_eq!(created["delivery"]["review_version"], 0);

    // Other prover cannot accept/repair/dispute/retract or distinguish existing vs unknown ID.
    let missing_err = svc
        .decide_delivery(
            &bo,
            &CloseoutDeliveryDecision {
                delivery_id: 99999,
                epoch: 1,
                action: "retracted".into(),
                note: String::new(),
                expected_review_version: None,
                expected_status: None,
            },
            101.0,
        )
        .await
        .unwrap_err();
    for action in ["accepted", "repair", "disputed", "retracted"] {
        let err = svc
            .decide_delivery(
                &bo,
                &CloseoutDeliveryDecision {
                    delivery_id: id,
                    epoch: 1,
                    action: action.into(),
                    note: String::new(),
                    expected_review_version: None,
                    expected_status: None,
                },
                101.0,
            )
            .await
            .unwrap_err();
        assert_eq!(err, missing_err, "action={action} leaked existence");
        assert!(matches!(err, DomainError::NotFound(_)));
    }

    // Author self-review is refused with 403 (even for a planner's own delivery).
    let plan_d = svc
        .record_delivery(&plan, &submission(2, "plan", "A"), 100.0)
        .await
        .unwrap();
    let plan_id = plan_d["delivery"]["delivery_id"].as_i64().unwrap();
    for (actor, did) in [(&ada, id), (&plan, plan_id)] {
        let err = svc
            .decide_delivery(
                actor,
                &CloseoutDeliveryDecision {
                    delivery_id: did,
                    epoch: 1,
                    action: "accepted".into(),
                    note: String::new(),
                    expected_review_version: None,
                    expected_status: None,
                },
                102.0,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, DomainError::Forbidden(_)));
    }

    // Planner cannot retract someone else's delivery.
    let err = svc
        .decide_delivery(
            &plan,
            &CloseoutDeliveryDecision {
                delivery_id: id,
                epoch: 1,
                action: "retracted".into(),
                note: String::new(),
                expected_review_version: None,
                expected_status: None,
            },
            102.0,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, DomainError::Forbidden(_)));

    // Planner marks repair (with CRLF note normalized) -> disputed -> resolves to accepted.
    let r1 = svc
        .decide_delivery(
            &plan,
            &CloseoutDeliveryDecision {
                delivery_id: id,
                epoch: 1,
                action: "repair".into(),
                note: "line1\r\nline2".into(),
                expected_review_version: Some(0),
                expected_status: Some("delivered_pending_review".into()),
            },
            103.0,
        )
        .await
        .unwrap();
    assert_eq!(r1["delivery"]["status"], "repair");
    assert_eq!(r1["delivery"]["review_version"], 1);
    assert_eq!(r1["events"].as_array().unwrap().len(), 2);
    assert_eq!(r1["events"][1]["note"], "line1\nline2");

    // Stale expected_review_version fails with 409.
    let stale = svc
        .decide_delivery(
            &plan,
            &CloseoutDeliveryDecision {
                delivery_id: id,
                epoch: 1,
                action: "disputed".into(),
                note: String::new(),
                expected_review_version: Some(0),
                expected_status: None,
            },
            104.0,
        )
        .await
        .unwrap_err();
    assert!(matches!(stale, DomainError::Conflict(_)));

    let r2 = svc
        .decide_delivery(
            &plan,
            &CloseoutDeliveryDecision {
                delivery_id: id,
                epoch: 1,
                action: "disputed".into(),
                note: "needs check".into(),
                expected_review_version: Some(1),
                expected_status: None,
            },
            104.0,
        )
        .await
        .unwrap();
    assert_eq!(r2["delivery"]["status"], "disputed");

    let r3 = svc
        .decide_delivery(
            &plan,
            &CloseoutDeliveryDecision {
                delivery_id: id,
                epoch: 1,
                action: "accepted".into(),
                note: "resolved".into(),
                expected_review_version: Some(2),
                expected_status: None,
            },
            105.0,
        )
        .await
        .unwrap();
    assert_eq!(r3["delivery"]["status"], "accepted");
    assert_eq!(r3["events"].as_array().unwrap().len(), 4);

    // Author cannot retract once accepted (terminal).
    let err = svc
        .decide_delivery(
            &ada,
            &CloseoutDeliveryDecision {
                delivery_id: id,
                epoch: 1,
                action: "retracted".into(),
                note: String::new(),
                expected_review_version: None,
                expected_status: None,
            },
            106.0,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, DomainError::Conflict(_)));

    // Author can retract own pending delivery.
    let ret = svc
        .decide_delivery(
            &plan,
            &CloseoutDeliveryDecision {
                delivery_id: plan_id,
                epoch: 1,
                action: "retracted".into(),
                note: "withdrawn".into(),
                expected_review_version: None,
                expected_status: None,
            },
            106.0,
        )
        .await
        .unwrap();
    assert_eq!(ret["delivery"]["status"], "retracted");
    db.finish().await;
}

#[tokio::test]
async fn disabled_bindings_hidden_from_prover_and_paused_projects_block_writes() {
    let Some(db) = PgTestDb::open("co_disabled").await else {
        return;
    };
    db.seed_closeout_base().await;
    let repo = db.repo.clone();
    seed_work(&db.pool, 1, "ada", "A").await;
    let active_svc = service(&repo);
    let ada = member_auth("ada", "prover");
    let plan = member_auth("plan", "planner");
    let created = active_svc
        .record_delivery(&ada, &submission(1, "ada", "A"), 100.0)
        .await
        .unwrap();
    let id = created["delivery"]["delivery_id"].as_i64().unwrap();

    // Disabled binding: prover gets exact same error as unbound task on list, blocker, decide.
    let dis_svc = ResearchCloseoutService::new(repo.clone(), catalog("active", false));
    let unbound_err = dis_svc
        .list_deliveries(
            &ada,
            &CloseoutDeliveryListQuery {
                project_id: "p".into(),
                task_id: "no-such-task".into(),
                after_delivery_id: None,
                limit: None,
            },
        )
        .await
        .unwrap_err();
    let dis_err = dis_svc
        .list_deliveries(
            &ada,
            &CloseoutDeliveryListQuery {
                project_id: "p".into(),
                task_id: "t1".into(),
                after_delivery_id: None,
                limit: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(dis_err, unbound_err);

    // Planner still sees disabled binding error on decide/blocker, and can list for audit.
    assert!(dis_svc
        .list_deliveries(
            &plan,
            &CloseoutDeliveryListQuery {
                project_id: "p".into(),
                task_id: "t1".into(),
                after_delivery_id: None,
                limit: None,
            },
        )
        .await
        .is_ok());
    assert!(matches!(
        dis_svc
            .decide_delivery(
                &plan,
                &CloseoutDeliveryDecision {
                    delivery_id: id,
                    epoch: 1,
                    action: "accepted".into(),
                    note: String::new(),
                    expected_review_version: None,
                    expected_status: None,
                },
                105.0,
            )
            .await
            .unwrap_err(),
        DomainError::Forbidden(_)
    ));

    // Paused project allows listing & idempotent replay, rejects new write / decide / blocker.
    let paused_svc = ResearchCloseoutService::new(repo.clone(), catalog("paused", true));
    let replay = paused_svc
        .record_delivery(&ada, &submission(1, "ada", "A"), 110.0)
        .await
        .unwrap();
    assert_eq!(replay["duplicate"], true);
    assert!(paused_svc
        .list_deliveries(
            &ada,
            &CloseoutDeliveryListQuery {
                project_id: "p".into(),
                task_id: "t1".into(),
                after_delivery_id: None,
                limit: None,
            },
        )
        .await
        .is_ok());
    seed_work(&db.pool, 2, "ada", "A").await;
    assert!(matches!(
        paused_svc
            .record_delivery(&ada, &submission(2, "ada", "A"), 111.0)
            .await
            .unwrap_err(),
        DomainError::Forbidden(_)
    ));
    db.finish().await;
}

#[tokio::test]
async fn validation_rejects_secrets_invisible_chars_bad_ids_and_purposes() {
    let Some(db) = PgTestDb::open("co_validation").await else {
        return;
    };
    db.seed_closeout_base().await;
    let repo = db.repo.clone();
    seed_work(&db.pool, 1, "ada", "A").await;
    let svc = service(&repo);
    let ada = member_auth("ada", "prover");
    let plan = member_auth("plan", "planner");
    let host_admin = AuthContext {
        member_id: None,
        roles: ["admin".into()].into_iter().collect(),
        primary_role: Some("admin".into()),
        ..Default::default()
    };

    // Static host admin without member_id gets 403 (not 401) on writes, 200 on list & blocker.
    assert!(matches!(
        svc.record_delivery(&host_admin, &submission(1, "ada", "A"), 100.0)
            .await
            .unwrap_err(),
        DomainError::Forbidden(_)
    ));
    assert!(svc
        .delivery_blocker(
            &host_admin,
            &CloseoutDeliveryBlockerQuery {
                project_id: "p".into(),
                task_id: "t1".into(),
                target_version: 1,
                direction: Some("A".into()),
                direction_sha256: None,
                input_fingerprint: "fp-1".into(),
                attempt_purpose: "new".into(),
                work_id: None,
            },
        )
        .await
        .is_ok());

    // event_ids bounds: 0 and > i64::MAX rejected with 400.
    for bad in [0_u64, u64::MAX] {
        let mut s = submission(1, "ada", "A");
        s.event_ids = vec![bad];
        assert!(matches!(
            svc.record_delivery(&ada, &s, 100.0).await.unwrap_err(),
            DomainError::BadRequest(_)
        ));
    }

    // Unknown attempt_purpose rejected with 400; invisible char rejected with 400; foreign instance 403.
    let mut bad_p = submission(1, "ada", "A");
    bad_p.attempt_purpose = "bogus".into();
    assert!(matches!(
        svc.record_delivery(&ada, &bad_p, 100.0).await.unwrap_err(),
        DomainError::BadRequest(_)
    ));
    let mut bad_inv = submission(1, "ada", "A");
    bad_inv.input_fingerprint = "fp\u{200B}1".into();
    assert!(matches!(
        svc.record_delivery(&ada, &bad_inv, 100.0)
            .await
            .unwrap_err(),
        DomainError::BadRequest(_)
    ));
    let mut bad_inst = submission(1, "ada", "A");
    bad_inst.instance_id = "bo:inst".into();
    assert!(matches!(
        svc.record_delivery(&ada, &bad_inst, 100.0)
            .await
            .unwrap_err(),
        DomainError::Forbidden(_)
    ));

    // All 7 valid purposes accepted (using distinct work_ids / fingerprints).
    for (idx, purpose) in [
        "new",
        "repair",
        "new_evidence",
        "new_version",
        "independent_reproduce",
        "handover_recovery",
        "recovered_handoff",
    ]
    .iter()
    .enumerate()
    {
        let wid = (idx as u64) + 1;
        if wid > 1 {
            seed_work(&db.pool, wid, "ada", "A").await;
        }
        let mut s = submission(wid, "ada", "A");
        s.attempt_purpose = (*purpose).into();
        let res = svc.record_delivery(&ada, &s, 100.0).await.unwrap();
        assert_eq!(res["delivery"]["attempt_purpose"], *purpose);
    }

    // Note containing a ProofMesh secret or invisible bidi char rejected with 400.
    let secret = format!("pm_{}", "A".repeat(43));
    for bad_note in [format!("leaked {secret}"), "hi\u{202E}there".into()] {
        let err = svc
            .decide_delivery(
                &plan,
                &CloseoutDeliveryDecision {
                    delivery_id: 1,
                    epoch: 1,
                    action: "accepted".into(),
                    note: bad_note,
                    expected_review_version: None,
                    expected_status: None,
                },
                105.0,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, DomainError::BadRequest(_)));
    }

    // Blocker query accepts direction_sha256, rejects mismatched direction + sha256, redacts cross-member id.
    let bo = member_auth("bo", "prover");
    let sha = direction_sha256("A");
    let blocked = svc
        .delivery_blocker(
            &bo,
            &CloseoutDeliveryBlockerQuery {
                project_id: "p".into(),
                task_id: "t1".into(),
                target_version: 1,
                direction: None,
                direction_sha256: Some(sha.clone()),
                input_fingerprint: "fp-1".into(),
                attempt_purpose: "new".into(),
                work_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(blocked["blocked"], true);
    assert_eq!(blocked["advisory"], true);
    let reason = blocked["reason"].as_str().unwrap();
    assert!(!reason.contains("ada") && !reason.contains("work_id=1"));

    // Planner sees full blocker detail.
    let plan_blocked = svc
        .delivery_blocker(
            &plan,
            &CloseoutDeliveryBlockerQuery {
                project_id: "p".into(),
                task_id: "t1".into(),
                target_version: 1,
                direction: Some("A".into()),
                direction_sha256: Some(sha),
                input_fingerprint: "fp-1".into(),
                attempt_purpose: "new".into(),
                work_id: None,
            },
        )
        .await
        .unwrap();
    assert!(plan_blocked["reason"]
        .as_str()
        .unwrap()
        .contains("member=ada"));

    // Mismatched direction & direction_sha256 -> 400.
    assert!(matches!(
        svc.delivery_blocker(
            &bo,
            &CloseoutDeliveryBlockerQuery {
                project_id: "p".into(),
                task_id: "t1".into(),
                target_version: 1,
                direction: Some("B".into()),
                direction_sha256: Some(direction_sha256("A")),
                input_fingerprint: "fp-1".into(),
                attempt_purpose: "new".into(),
                work_id: None,
            },
        )
        .await
        .unwrap_err(),
        DomainError::BadRequest(_)
    ));
    db.finish().await;
}

#[tokio::test]
async fn e1b_assigned_reviewer_receipts_and_scoped_summary() {
    use pm_domain::research_closeout_ext::{
        AssignReviewerInput, IssueContributionReceiptInput, ReverseContributionReceiptInput,
    };

    let Some(db) = PgTestDb::open("co_e1b_summary").await else {
        return;
    };
    db.seed_closeout_base().await;
    let repo = db.repo.clone();
    seed_work(&db.pool, 1, "ada", "A").await;
    let cat = Arc::new(
        ResearchProjectCatalog::from_json_str(
            &json!({
                "schema_version": 1,
                "projects": [{
                    "project_id": "p",
                    "display_name": "Pilot",
                    "status": "active",
                    "version": "v1",
                    "summary": "s",
                    "directions": [{"id": "A", "label": "A", "description": "d"}],
                    "maintainers": [],
                    "cost_hint": "",
                    "acceptance": [],
                    "recent_results": [],
                    "task_bindings": [
                        {"task_id": "t1", "authorization_source": "approved", "allowed_work_types": ["exploration"], "max_concurrent": 2, "enabled": true},
                        {"task_id": "t_hidden", "authorization_source": "approved", "allowed_work_types": ["exploration"], "max_concurrent": 1, "enabled": false}
                    ]
                }]
            })
            .to_string(),
        )
        .unwrap(),
    );
    let svc = ResearchCloseoutService::new(repo.clone(), cat).with_extended(repo.clone());
    let ada = member_auth("ada", "prover");
    let bo = member_auth("bo", "prover");
    let cy = member_auth("cy", "prover");
    let plan = member_auth("plan", "planner");

    let created = svc
        .record_delivery(&ada, &submission(1, "ada", "A"), 100.0)
        .await
        .unwrap();
    let did = created["delivery"]["delivery_id"].as_i64().unwrap();

    // Non-planner cannot assign; assigning author is rejected.
    assert!(matches!(
        svc.assign_reviewer(
            &bo,
            &AssignReviewerInput {
                delivery_id: did,
                reviewer_member: "cy".into()
            },
            101.0
        )
        .await
        .unwrap_err(),
        DomainError::Forbidden(_)
    ));
    assert!(matches!(
        svc.assign_reviewer(
            &plan,
            &AssignReviewerInput {
                delivery_id: did,
                reviewer_member: "ada".into()
            },
            101.0
        )
        .await
        .unwrap_err(),
        DomainError::BadRequest(_)
    ));

    // Assign Bo; Cy still gets uniform 404; Bo cannot retract; Bo can accept.
    svc.assign_reviewer(
        &plan,
        &AssignReviewerInput {
            delivery_id: did,
            reviewer_member: "bo".into(),
        },
        101.0,
    )
    .await
    .unwrap();
    assert!(matches!(
        svc.decide_delivery(
            &cy,
            &CloseoutDeliveryDecision {
                delivery_id: did,
                epoch: 1,
                action: "accepted".into(),
                note: "".into(),
                expected_review_version: None,
                expected_status: None
            },
            102.0
        )
        .await
        .unwrap_err(),
        DomainError::NotFound(_)
    ));
    assert!(matches!(
        svc.decide_delivery(
            &bo,
            &CloseoutDeliveryDecision {
                delivery_id: did,
                epoch: 1,
                action: "retracted".into(),
                note: "".into(),
                expected_review_version: None,
                expected_status: None
            },
            102.0
        )
        .await
        .unwrap_err(),
        DomainError::Forbidden(_)
    ));
    let dec = svc
        .decide_delivery(
            &bo,
            &CloseoutDeliveryDecision {
                delivery_id: did,
                epoch: 1,
                action: "accepted".into(),
                note: "lgtm".into(),
                expected_review_version: Some(0),
                expected_status: None,
            },
            103.0,
        )
        .await
        .unwrap();
    assert_eq!(dec["delivery"]["status"], "accepted");

    // Cross-task summary hides disabled `t_hidden` and Ada's count from Cy.
    let cy_sum = svc.cross_task_summary(&cy, None).await.unwrap();
    let cy_tasks = cy_sum["tasks"].as_array().unwrap();
    assert_eq!(cy_tasks.len(), 1);
    assert_eq!(cy_tasks[0]["task_id"], "t1");
    assert_eq!(cy_tasks[0]["deliveries_accepted"], 0);
    let plan_sum = svc.cross_task_summary(&plan, None).await.unwrap();
    assert_eq!(plan_sum["tasks"].as_array().unwrap().len(), 2);

    // Contribution receipt issuance & reversal (scoped list).
    let r = svc
        .issue_contribution_receipt(
            &plan,
            &IssueContributionReceiptInput {
                project_id: "p".into(),
                task_id: "t1".into(),
                delivery_id: Some(did),
                member_id: "ada".into(),
                kind: "delivery_accepted".into(),
                units: 2,
                note: "ok".into(),
                idempotency_key: "k1".into(),
            },
            104.0,
        )
        .await
        .unwrap();
    let rid = r["receipt"]["receipt_id"].as_str().unwrap().to_string();
    assert_eq!(r["separate_from_internal_score"], true);
    let bo_list = svc
        .list_contribution_receipts(&bo, "p", "t1", None, None)
        .await
        .unwrap();
    assert!(bo_list["receipts"].as_array().unwrap().is_empty());
    let rev = svc
        .reverse_contribution_receipt(
            &plan,
            &ReverseContributionReceiptInput {
                receipt_id: rid,
                note: "dup".into(),
                idempotency_key: "k1-rev".into(),
            },
            105.0,
        )
        .await
        .unwrap();
    assert_eq!(rev["receipt"]["units"], -2);
    db.finish().await;
}

#[tokio::test]
async fn e1b_terminal_transition_clears_assignments_and_aux_cancel_fences_lease() {
    use pm_domain::research_closeout_ext::{
        AssignReviewerInput, CancelAuxTaskInput, ClaimAuxTaskInput, CreateAuxTaskInput,
    };

    let Some(db) = PgTestDb::open("co_e1b_terminal").await else {
        return;
    };
    db.seed_closeout_base().await;
    let repo = db.repo.clone();
    for (wid, dir) in [(1u64, "A"), (2u64, "B"), (3u64, "C")] {
        seed_work(&db.pool, wid, "ada", dir).await;
    }
    let cat = Arc::new(
        ResearchProjectCatalog::from_json_str(
            &json!({
                "schema_version": 1,
                "projects": [{
                    "project_id": "p",
                    "display_name": "Pilot",
                    "status": "active",
                    "version": "v1",
                    "summary": "s",
                    "directions": [{"id": "A", "label": "A", "description": "d"}],
                    "maintainers": [],
                    "cost_hint": "",
                    "acceptance": [],
                    "recent_results": [],
                    "task_bindings": [
                        {"task_id": "t1", "authorization_source": "approved", "allowed_work_types": ["exploration"], "max_concurrent": 2, "enabled": true}
                    ]
                }]
            })
            .to_string(),
        )
        .unwrap(),
    );
    let svc = ResearchCloseoutService::new(repo.clone(), cat).with_extended(repo.clone());
    let ada = member_auth("ada", "prover");
    let bo = member_auth("bo", "prover");
    let cy = member_auth("cy", "prover");
    let plan = member_auth("plan", "planner");

    let mut dids = Vec::new();
    for (wid, dir) in [(1u64, "A"), (2u64, "B"), (3u64, "C")] {
        let mut s = submission(wid, "ada", dir);
        s.input_fingerprint = format!("fp-{wid}");
        let res = svc.record_delivery(&ada, &s, 100.0).await.unwrap();
        dids.push(res["delivery"]["delivery_id"].as_i64().unwrap());
    }
    let (d1, d2, d3) = (dids[0], dids[1], dids[2]);

    // Planner accepts d1 while Bo and Cy are assigned -> both cleared.
    for reviewer in ["bo", "cy"] {
        svc.assign_reviewer(
            &plan,
            &AssignReviewerInput {
                delivery_id: d1,
                reviewer_member: reviewer.into(),
            },
            101.0,
        )
        .await
        .unwrap();
    }
    svc.decide_delivery(
        &plan,
        &CloseoutDeliveryDecision {
            delivery_id: d1,
            epoch: 1,
            action: "accepted".into(),
            note: "".into(),
            expected_review_version: Some(0),
            expected_status: None,
        },
        102.0,
    )
    .await
    .unwrap();
    assert!(
        svc.list_review_queue(&bo, None, None).await.unwrap()["entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        svc.list_review_queue(&cy, None, None).await.unwrap()["entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // Non-terminal repair on d2 completes only actor Bo; Cy stays assigned until retraction.
    for reviewer in ["bo", "cy"] {
        svc.assign_reviewer(
            &plan,
            &AssignReviewerInput {
                delivery_id: d2,
                reviewer_member: reviewer.into(),
            },
            101.0,
        )
        .await
        .unwrap();
    }
    svc.decide_delivery(
        &bo,
        &CloseoutDeliveryDecision {
            delivery_id: d2,
            epoch: 1,
            action: "repair".into(),
            note: "needs work".into(),
            expected_review_version: Some(0),
            expected_status: None,
        },
        102.0,
    )
    .await
    .unwrap();
    assert!(
        svc.list_review_queue(&bo, None, None).await.unwrap()["entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        svc.list_review_queue(&cy, None, None).await.unwrap()["entries"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    svc.decide_delivery(
        &ada,
        &CloseoutDeliveryDecision {
            delivery_id: d2,
            epoch: 1,
            action: "retracted".into(),
            note: "".into(),
            expected_review_version: Some(1),
            expected_status: None,
        },
        103.0,
    )
    .await
    .unwrap();
    assert!(
        svc.list_review_queue(&cy, None, None).await.unwrap()["entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // Dual reviewers on d3: Bo accepts -> Cy also cleared, pending_reviews == 0.
    for reviewer in ["bo", "cy"] {
        svc.assign_reviewer(
            &plan,
            &AssignReviewerInput {
                delivery_id: d3,
                reviewer_member: reviewer.into(),
            },
            101.0,
        )
        .await
        .unwrap();
    }
    svc.decide_delivery(
        &bo,
        &CloseoutDeliveryDecision {
            delivery_id: d3,
            epoch: 1,
            action: "accepted".into(),
            note: "".into(),
            expected_review_version: Some(0),
            expected_status: None,
        },
        104.0,
    )
    .await
    .unwrap();
    assert!(
        svc.list_review_queue(&cy, None, None).await.unwrap()["entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let cy_sum = svc.cross_task_summary(&cy, None).await.unwrap();
    assert_eq!(cy_sum["tasks"][0]["pending_reviews"], 0);

    // Aux cancel rejects expired and superseded lease holders.
    svc.create_aux_task(
        &plan,
        &CreateAuxTaskInput {
            aux_id: "aux-c".into(),
            project_id: "p".into(),
            task_id: "t1".into(),
            kind: "check".into(),
            input_snapshot: String::new(),
        },
        200.0,
    )
    .await
    .unwrap();
    svc.claim_aux_task(
        &ada,
        &ClaimAuxTaskInput {
            aux_id: "aux-c".into(),
            instance_id: "ada:1".into(),
            ttl_seconds: 60,
        },
        201.0,
    )
    .await
    .unwrap();
    assert!(matches!(
        svc.cancel_aux_task(
            &ada,
            &CancelAuxTaskInput {
                aux_id: "aux-c".into(),
                note: "late".into(),
            },
            300.0,
        )
        .await
        .unwrap_err(),
        DomainError::Forbidden(_)
    ));
    svc.claim_aux_task(
        &bo,
        &ClaimAuxTaskInput {
            aux_id: "aux-c".into(),
            instance_id: "bo:1".into(),
            ttl_seconds: 60,
        },
        300.0,
    )
    .await
    .unwrap();
    assert!(matches!(
        svc.cancel_aux_task(
            &ada,
            &CancelAuxTaskInput {
                aux_id: "aux-c".into(),
                note: "stale".into(),
            },
            310.0,
        )
        .await
        .unwrap_err(),
        DomainError::Forbidden(_)
    ));
    let cancelled = svc
        .cancel_aux_task(
            &bo,
            &CancelAuxTaskInput {
                aux_id: "aux-c".into(),
                note: "done".into(),
            },
            310.0,
        )
        .await
        .unwrap();
    assert_eq!(cancelled["aux"]["state"], "cancelled");
    assert!(matches!(
        svc.cancel_aux_task(
            &plan,
            &CancelAuxTaskInput {
                aux_id: "aux-c".into(),
                note: "again".into(),
            },
            311.0,
        )
        .await
        .unwrap_err(),
        DomainError::Conflict(_)
    ));
    assert!(matches!(
        svc.cancel_aux_task(
            &plan,
            &CancelAuxTaskInput {
                aux_id: "missing-aux".into(),
                note: String::new(),
            },
            311.0,
        )
        .await
        .unwrap_err(),
        DomainError::NotFound(_)
    ));
    db.finish().await;
}
