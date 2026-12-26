use super::*;
use sqlx::Connection;

#[test]
fn physical_version_is_scoped_to_database_and_snapshot() {
    fn scope(source: &str, xmin: i64, xmax: i64) -> Scope {
        Scope {
            source: source.into(),
            xmin,
            xmax,
        }
    }

    let epoch = 1_i64 << 32;
    // An unrelated long-running transaction may hold xmin back while another
    // writer has already committed. Before wrap there is no ambiguous ID.
    assert!(scope("a", 10, 20).allows(&scope("a", 10, 21), 15));
    let old = scope("a", epoch - 5, epoch - 1);
    let next = scope("a", epoch + 3, epoch + 8);
    assert!(old.allows(&next, epoch - 6));
    assert!(!old.allows(&next, epoch - 5)); // in progress at the first read
    assert!(!old.allows(&next, 7)); // reused across the wrap
    assert!(old.allows(&next, 8)); // xmax is exclusive
    assert!(!next.allows(&old, 8));
    assert!(!old.allows(&scope("b", epoch + 3, epoch + 8), 8));
    assert!(!old.allows(&scope("a", epoch + 3, 2 * epoch), 8));
}

#[test]
fn field_boundaries_are_part_of_the_fingerprint() {
    assert_ne!(fingerprint("ab", "c"), fingerprint("a", "bc"));
    assert_ne!(fingerprint("ab", "c"), fingerprint("a\n", "c"));
}

async fn executions(db: &mut PgConnection, statement: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT coalesce(sum(generic_plans + custom_plans), 0)::bigint
         FROM pg_prepared_statements WHERE statement=$1",
    )
    .bind(statement)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn read_snapshot(cache: &LiveCache, db: &mut PgConnection) -> Vec<ContributionNode> {
    let mut tx = db.begin().await.unwrap();
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await
        .unwrap();
    let nodes = cache.nodes(&mut tx).await.unwrap();
    tx.commit().await.unwrap();
    nodes
}

fn expire(cache: &mut LiveCache) {
    let snapshot = Arc::get_mut(cache.lines.get_mut().unwrap()).unwrap();
    snapshot.last_check = Some(Instant::now() - CHECK_INTERVAL);
}

#[tokio::test]
async fn pg_idle_hits_rotate_bounded_checks_without_reloading_unchanged_bodies() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let mut db = PgConnection::connect(&dsn).await.unwrap();
    // Isolated to this connection, with the same source types as nodes.
    sqlx::query(
        "CREATE TEMP TABLE nodes AS
         SELECT i AS seq, 'n'||i AS node_id, NULL::text AS parent_node_id, 1 AS version,
                CASE WHEN i%2=0 THEN 'VERIFIED' ELSE 'DECOMPOSED' END AS status,
                'normal'::text AS difficulty, 'demo'::text AS contributor, 'm'::text AS model_id,
                NULL::text AS harness, 'True'::text AS statement, $1::text AS verified_body,
                'xyz'::text AS verified_helpers, NULL::text AS glue_proof, 'glue'::text AS glue_helpers
         FROM generate_series(0,128) i",
    )
    .bind("α\r\nβ\u{85}γ\u{2028}\u{1f}\u{2029}")
    .execute(&mut db)
    .await
    .unwrap();
    let mut cache = LiveCache::default();
    let cold = read_snapshot(&cache, &mut db).await;
    assert_eq!(cold.len(), 129);
    assert_eq!(cold[0].proof_lines, Some(4));
    assert_eq!(cold[1].proof_lines, Some(1));
    assert_eq!(read_snapshot(&cache, &mut db).await, cold);
    assert_eq!(executions(&mut db, BODIES).await, 3);
    assert_eq!(executions(&mut db, FINGERPRINTS).await, 0);

    let first = cache.current().entries["n0"].checked;
    for remaining in [65, 1, 0] {
        expire(&mut cache);
        assert_eq!(read_snapshot(&cache, &mut db).await, cold);
        assert_eq!(read_snapshot(&cache, &mut db).await, cold);
        let unchanged = cache
            .current()
            .entries
            .values()
            .filter(|e| e.checked == first)
            .count();
        assert_eq!(unchanged, remaining);
    }
    assert_eq!(executions(&mut db, FINGERPRINTS).await, 3);
    assert_eq!(executions(&mut db, BODIES).await, 3);

    // Simulate an apparent version match with a stale digest and count.
    expire(&mut cache);
    {
        let snapshot = Arc::get_mut(cache.lines.get_mut().unwrap()).unwrap();
        let stale = Arc::make_mut(snapshot.entries.get_mut("n0").unwrap());
        stale.checked = first;
        stale.fingerprint = fingerprint("wrong", "");
        stale.lines = 99;
    }
    assert_eq!(read_snapshot(&cache, &mut db).await, cold);
    assert_eq!(executions(&mut db, BODIES).await, 4);

    sqlx::query("UPDATE pg_temp.nodes SET verified_helpers=E'x\\nz' WHERE node_id='n0'")
        .execute(&mut db)
        .await
        .unwrap();
    let corrected = read_snapshot(&cache, &mut db).await;
    assert_eq!(corrected[0].proof_lines, Some(5));
    assert_eq!(corrected[1..], cold[1..]);
    assert_eq!(executions(&mut db, BODIES).await, 5);

    sqlx::query("UPDATE pg_temp.nodes SET status='DECOMPOSED', version=2 WHERE node_id='n0'")
        .execute(&mut db)
        .await
        .unwrap();
    sqlx::query("UPDATE pg_temp.nodes SET contributor=NULL WHERE node_id='n1'")
        .execute(&mut db)
        .await
        .unwrap();
    let changed = read_snapshot(&cache, &mut db).await;
    assert_eq!(changed[0].proof_lines, Some(1));
    assert_eq!(changed[1].proof_lines, None);
    assert_eq!(executions(&mut db, BODIES).await, 6);
    assert_eq!(cache.current().entries.len(), 128);
    db.close().await.unwrap();
}
