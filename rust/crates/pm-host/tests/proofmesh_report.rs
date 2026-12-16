//! #507 transport integration: the proofmesh report tick against a mock
//! receiver. Covers posted (ledger events + staging reported), pending
//! (attempt burned, batch kept) and the switch gate (off = no tick, no
//! request at all).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories};
use serde_json::{json, Value};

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

async fn setting(pool: &PgPoolHandle, name: &str, v: Value) {
    sqlx::query(
        "INSERT INTO runtime_settings(name,value,version) VALUES($1,$2,1) \
         ON CONFLICT(name) DO UPDATE SET value=excluded.value,version=runtime_settings.version+1",
    )
    .bind(name)
    .bind(v.to_string())
    .execute(pool.pool())
    .await
    .unwrap();
}

async fn staging(pool: &PgPoolHandle) -> Value {
    let raw: String =
        sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name='problem_pass_staging'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    serde_json::from_str(&raw).unwrap()
}

/// Mock receiver: answers each connection with the next queued verdict and
/// reports the request headers it saw back over the channel.
fn spawn_receiver(verdicts: Vec<Value>) -> (String, mpsc::Receiver<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for verdict in verdicts {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buf = Vec::new();
            let mut header_end = None;
            let mut chunk = [0u8; 1024];
            while let Ok(n) = stream.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                header_end = Some(pos);
                // Body length is small in tests; read what is buffered plus a drain.
                stream
                    .set_read_timeout(Some(Duration::from_millis(200)))
                    .ok();
                while let Ok(n) = stream.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                break;
            }
            let headers = header_end
                .map(|pos| String::from_utf8_lossy(&buf[..pos]).to_string())
                .unwrap_or_default()
                .to_lowercase();
            tx.send(json!({
                "verdict": verdict,
                "signed": headers.contains("x-pm-signature:"),
                "uid_header": headers.contains("x-pm-uid:"),
                "time_header": headers.contains("x-pm-time:"),
            }))
            .unwrap();
            let body = verdict.to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.flush();
        }
    });
    (format!("http://{addr}"), rx)
}

#[tokio::test]
async fn report_tick_posts_pending_and_respects_the_switch() {
    let Some(dsn) = test_dsn() else { return };
    let schema = format!(
        "pm_report_{}_{}",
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
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(dsn).with_schema(&schema))
        .await
        .unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        1_700_000_000.,
    )
    .await
    .unwrap();

    // Switches on; roster for the two cluster members.
    setting(&pool, "goldbach_report_enabled", json!({"enabled": true})).await;
    setting(&pool, "internal_score_ledger", json!({"enabled": true})).await;
    for (uid, login, member) in [(101i64, "alice", "m-a"), (102, "bob", "m-b")] {
        sqlx::query(
            "INSERT INTO github_members(github_id, login, member_id, roles, joined_at, legacy_blocked) \
             VALUES($1,$2,$3,'[]',0,0)",
        )
        .bind(uid)
        .bind(login)
        .bind(member)
        .execute(pool.pool())
        .await
        .unwrap();
    }
    let item = |key: &str| {
        json!({
            "receipt_key": key,
            "task_id": "L-g1",
            "ratio_vector": {"m-a": 0.6, "m-b": 0.4},
            "captured_at": 1.0,
            "confirmed": false,
            "confirmed_points": 0.0,
            "desk": "D1",
            "gap": "L-g1",
            "run_id": 42,
            "version": 1,
            "total_points": 100.0,
            "reported": false,
            "report_attempts": 0,
            "report_stuck": false,
        })
    };
    setting(
        &pool,
        "problem_pass_staging",
        json!({"schema_version": 2, "captured_at": 1.0, "items": [item("sub-1"), item("sub-2")]}),
    )
    .await;

    // Tick 1: posted for sub-1, pending for sub-2.
    let (base_url, rx) = spawn_receiver(vec![
        json!({"status": "posted", "awards": [{"uid": 101, "points": 60}, {"uid": 102, "points": 40}]}),
        json!({"status": "pending"}),
    ]);
    let ledger = PgRepositories::new(pool.clone());
    let client = reqwest::Client::new();
    let advanced = pm_host::proofmesh_report::report_tick(
        &pool,
        &ledger,
        &client,
        &base_url,
        b"transport-test-secret",
        101,
        1_700_000_100.,
    )
    .await
    .unwrap();
    assert_eq!(advanced, 2);
    let seen: Value = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(seen["signed"], json!(true));
    assert_eq!(seen["uid_header"], json!(true));
    assert_eq!(seen["time_header"], json!(true));

    let doc = staging(&pool).await;
    let items = doc["items"].as_array().unwrap();
    assert_eq!(items[0]["reported"], json!(true));
    assert_eq!(items[1]["reported"], json!(false));
    assert_eq!(items[1]["report_attempts"], json!(1));

    let events: Vec<(String, f64)> = sqlx::query_as(
        "SELECT member_id, points FROM internal_score_events WHERE source='problem_pass' ORDER BY member_id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0], ("m-a".to_string(), 60.0));
    assert_eq!(events[1], ("m-b".to_string(), 40.0));

    // Tick 2: sub-1 is reported, sub-2 retries the pending verdict once more.
    let (base_url2, rx2) = spawn_receiver(vec![json!({"status": "pending"})]);
    let advanced = pm_host::proofmesh_report::report_tick(
        &pool,
        &ledger,
        &client,
        &base_url2,
        b"transport-test-secret",
        101,
        1_700_000_200.,
    )
    .await
    .unwrap();
    assert_eq!(advanced, 1);
    drop(rx2);

    // Ledger switch off: a posted verdict is not applied and the batch is
    // kept for a later tick (no silent loss, no reported flag, no burn).
    setting(&pool, "internal_score_ledger", json!({"enabled": false})).await;
    let (base_url_ledger_off, rx_ledger_off) =
        spawn_receiver(vec![json!({"status": "posted", "awards": []})]);
    let advanced = pm_host::proofmesh_report::report_tick(
        &pool,
        &ledger,
        &client,
        &base_url_ledger_off,
        b"transport-test-secret",
        101,
        1_700_000_250.,
    )
    .await
    .unwrap();
    assert_eq!(advanced, 0);
    let doc = staging(&pool).await;
    let items = doc["items"].as_array().unwrap();
    assert_eq!(items[1]["reported"], json!(false));
    assert_eq!(items[1]["report_attempts"], json!(2));
    drop(rx_ledger_off);
    setting(&pool, "internal_score_ledger", json!({"enabled": true})).await;

    // Oversized receiver body: burned as malformed, batch kept unreported.
    let huge = json!({"status": "posted", "padding": "x".repeat(66_560)});
    let (base_url_huge, rx_huge) = spawn_receiver(vec![huge]);
    let advanced = pm_host::proofmesh_report::report_tick(
        &pool,
        &ledger,
        &client,
        &base_url_huge,
        b"transport-test-secret",
        101,
        1_700_000_260.,
    )
    .await
    .unwrap();
    assert_eq!(advanced, 1);
    let doc = staging(&pool).await;
    let items = doc["items"].as_array().unwrap();
    assert_eq!(items[1]["reported"], json!(false));
    assert_eq!(items[1]["report_attempts"], json!(3));
    drop(rx_huge);

    // Non-loopback plaintext scheme refused: no request at all.
    let advanced = pm_host::proofmesh_report::report_tick(
        &pool,
        &ledger,
        &client,
        "http://receiver.example",
        b"transport-test-secret",
        101,
        1_700_000_270.,
    )
    .await
    .unwrap();
    assert_eq!(advanced, 0);

    // The loop entrypoint shares the same guards: an empty secret is refused
    // before any request (review blocking 1).
    let advanced = pm_host::proofmesh_report::report_tick_with_stop(
        &pool,
        &ledger,
        &client,
        "http://127.0.0.1:9",
        b"",
        101,
        1_700_000_280.,
        None,
    )
    .await
    .unwrap();
    assert_eq!(advanced, 0);

    // Switch off: no request, nothing moves.
    setting(&pool, "goldbach_report_enabled", json!({"enabled": false})).await;
    let (base_url3, rx3) = spawn_receiver(vec![json!({"status": "posted", "awards": []})]);
    let advanced = pm_host::proofmesh_report::report_tick(
        &pool,
        &ledger,
        &client,
        &base_url3,
        b"transport-test-secret",
        101,
        1_700_000_300.,
    )
    .await
    .unwrap();
    assert_eq!(advanced, 0);
    assert!(rx3.recv_timeout(Duration::from_millis(300)).is_err());

    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
}
