//! Exercise the same member and instance gates with and without a member cap.
use super::*;

const MEMBER: &str = "Ada:team";
const AGENT: &str = "Ada:team:1";
const JOB: &str = "vj_00000000000000000000000000000001";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Write {
    Renew,
    Checkpoint,
    Ack,
    Final,
}

async fn setup(write: Write) -> Option<QueueCasFixture> {
    let f = queue_cas_fixture("pm_lease_gate", 5).await?;
    f.insert_task("t").await;
    for node in ["old", "new"] {
        f.insert_open_node("t", node).await;
    }
    sqlx::query("INSERT INTO prover_instances(member_id,slot,agent_id) VALUES ($1,1,$2)")
        .bind(MEMBER)
        .bind(AGENT)
        .execute(f.pool.pool())
        .await
        .unwrap();
    f.claim("old", AGENT, MEMBER, 400.).await;
    if write == Write::Renew {
        sqlx::query("UPDATE nodes SET initial_activity_deadline_at=NULL WHERE node_id='old'")
            .execute(f.pool.pool())
            .await
            .unwrap();
    }
    if write == Write::Ack {
        let mut req = external_reserve_req(
            "verify_draft",
            JOB,
            "old",
            "t",
            AGENT,
            MEMBER,
            1,
            1,
            "draft",
            900.,
        );
        req.verifier_request_id = "pending-draft".into();
        f.repo.reserve_external_job(&req).await.unwrap();
    }
    Some(f)
}

async fn apply(repo: &PgRepositories, write: Write, now: f64) -> Result<(), DataError> {
    match write {
        Write::Renew => {
            repo.renew_lease(&RenewLeaseRequest {
                node_id: "old".into(),
                agent_id: AGENT.into(),
                lease_epoch: Some(1),
                lease_ttl_seconds: 1200.,
                now,
                ..Default::default()
            })
            .await?;
        }
        Write::Checkpoint => {
            repo.save_checkpoint(&SaveCheckpointRequest {
                node_id: "old".into(),
                agent_id: AGENT.into(),
                member_key: MEMBER.into(),
                checkpoint_code: "by trivial".into(),
                lease_epoch: Some(1),
                submission_id: Some("save".into()),
                request_digest: Some("a".repeat(64)),
                now,
                ..Default::default()
            })
            .await?;
        }
        Write::Ack => {
            repo.attach_external_job_request(JOB, "accepted", "{}", now)
                .await?
                .unwrap();
        }
        Write::Final => {
            repo.reserve_external_job(&external_reserve_req(
                "submit_proof",
                JOB,
                "old",
                "t",
                AGENT,
                MEMBER,
                1,
                1,
                "final",
                now,
            ))
            .await?;
        }
    }
    Ok(())
}

async fn wait_for_blocked(db: &mut sqlx::PgConnection, blocker: Option<i32>, count: i64) -> i32 {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(pid) = sqlx::query_scalar(
                "SELECT min(pid) FROM pg_locks WHERE NOT granted
                 AND COALESCE($1,pg_backend_pid()) = ANY(pg_blocking_pids(pid))
                 HAVING count(DISTINCT pid) >= $2",
            )
            .bind(blocker)
            .bind(count)
            .fetch_optional(&mut *db)
            .await
            .unwrap()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("expected a blocked transaction")
}

#[tokio::test]
async fn extensions_hold_both_gates_until_commit_so_old_expiry_cannot_free_a_slot() {
    for write in [Write::Renew, Write::Checkpoint, Write::Ack] {
        let Some(f) = setup(write).await else { return };
        // Pause after the node update, while other snapshots still see expiry 1000.
        let mut holder = f.pool.begin_read_write().await.unwrap();
        sqlx::query("SELECT 1 FROM contribution_sessions WHERE node_id='old' FOR UPDATE")
            .fetch_one(&mut *holder)
            .await
            .unwrap();
        let compete = async {
            let writer = wait_for_blocked(&mut holder, None, 1).await;
            let same_slot = ClaimNodeRequest {
                node_id: "new".into(),
                agent_id: AGENT.into(),
                member_key: MEMBER.into(),
                lease_ttl_seconds: 600.,
                now: 1001.,
                ..Default::default()
            };
            let sibling = ClaimNodeRequest {
                agent_id: format!("{MEMBER}:2"),
                max_active_leases_per_member: Some(1),
                ..same_slot.clone()
            };
            let (instance, member, ()) = tokio::join!(
                f.repo.claim_node(&same_slot, &|_| false),
                f.repo.claim_node(&sibling, &|_| false),
                async {
                    wait_for_blocked(&mut holder, Some(writer), 2).await;
                    holder.commit().await.unwrap();
                }
            );
            for (result, reason) in [(instance, "INSTANCE_BUSY"), (member, "LEASE_LIMIT_REACHED")] {
                assert!(
                    matches!(&result, Err(DataError::Conflict(msg)) if msg.contains(reason)),
                    "{write:?} expected {reason}, got {result:?}"
                );
            }
        };
        let (result, ()) = tokio::join!(apply(&f.repo, write, 990.), compete);
        result.unwrap();
        assert!(f.lease_deadlines("old").await.0 > 1001.);
        assert_eq!(
            f.repo
                .list_active_leases(MEMBER, 1001.)
                .await
                .unwrap()
                .len(),
            1
        );
        if write == Write::Checkpoint {
            apply(&f.repo, write, 5000.).await.unwrap(); // Receipt survives expiry.
        }
        f.cleanup().await;
    }
}

#[tokio::test]
async fn extension_lock_order_and_post_wait_lease_and_session_deadlines() {
    for write in [Write::Renew, Write::Checkpoint, Write::Ack, Write::Final] {
        for session in [false, true] {
            let Some(f) = setup(write).await else { return };
            if session {
                sqlx::query("UPDATE nodes SET session_deadline_at=950 WHERE node_id='old'")
                    .execute(f.pool.pool())
                    .await
                    .unwrap();
            }
            let before = f.lease_deadlines("old").await;
            let mut holder = f.pool.begin_read_write().await.unwrap();
            // Exercise both wait points. A check between the two locks is too early.
            if session {
                sqlx::query("SELECT 1 FROM prover_instances WHERE agent_id=$1 FOR UPDATE")
                    .bind(AGENT)
                    .fetch_one(&mut *holder)
                    .await
                    .unwrap();
            } else {
                sqlx::query("SELECT 1 FROM nodes WHERE node_id='old' FOR UPDATE")
                    .fetch_one(&mut *holder)
                    .await
                    .unwrap();
            }
            let release = async {
                wait_for_blocked(&mut holder, None, 1).await;
                // The writer must already own the exact member gate (embedded colon)
                // and cannot have locked the node or job while waiting for the instance.
                let free: bool = sqlx::query_scalar(
                    "SELECT pg_try_advisory_xact_lock(hashtext('pm_member_lease'),
                     hashtext(current_schema() || ':' || lower($1)))",
                )
                .bind(MEMBER)
                .fetch_one(&mut *holder)
                .await
                .unwrap();
                assert!(!free, "{write:?} bypassed the member gate");
                if session {
                    sqlx::query("SELECT 1 FROM nodes WHERE node_id='old' FOR UPDATE NOWAIT")
                        .fetch_one(&mut *holder)
                        .await
                        .unwrap();
                } else {
                    let unlocked = sqlx::query(
                        "SELECT 1 FROM prover_instances WHERE agent_id=$1 FOR UPDATE SKIP LOCKED",
                    )
                    .bind(AGENT)
                    .fetch_optional(&mut *holder)
                    .await
                    .unwrap();
                    assert!(unlocked.is_none(), "{write:?} bypassed the instance gate");
                }
                if write == Write::Ack {
                    sqlx::query("SELECT 1 FROM external_verification_jobs WHERE job_id=$1 FOR UPDATE NOWAIT")
                        .bind(JOB).fetch_one(&mut *holder).await.unwrap();
                }
                tokio::time::sleep(Duration::from_millis(80)).await;
                holder.commit().await.unwrap();
            };
            let deadline = if session { 950. } else { 1000. };
            let (result, ()) = tokio::join!(apply(&f.repo, write, deadline - 0.03), release);
            if write == Write::Ack {
                // Persist the remote acceptance but do not credit the expired lease.
                result.unwrap();
            } else {
                assert!(
                    matches!(result, Err(DataError::Conflict(_))),
                    "{write:?}: {result:?}"
                );
            }
            assert_eq!(f.lease_deadlines("old").await, before);
            let state: (String, Option<String>, f64) = sqlx::query_as(
                "SELECT status,draft_checkpoint,last_activity_at FROM nodes
                 JOIN contribution_sessions USING(node_id,lease_epoch) WHERE node_id='old'",
            )
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
            assert_eq!(state, ("LEASED".into(), None, 400.));
            if write == Write::Final {
                assert!(f.repo.get_external_job(JOB).await.unwrap().is_none());
            }
            f.cleanup().await;
        }
    }
}
