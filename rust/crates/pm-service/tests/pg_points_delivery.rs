//! Exercise the real outbox, HTTP transport and acknowledgements together.
use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_service::points::{PointsRuntime, PointsServiceClient, ScoringMode};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

#[path = "../../pm-data/tests/common/test_schema.rs"]
mod test_schema;

async fn read_claim(stream: &mut TcpStream) -> Value {
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        header.push(stream.read_u8().await.unwrap());
    }
    let header = String::from_utf8(header).unwrap().to_ascii_lowercase();
    assert!(header.starts_with("post /v1/claims "));
    let size = header
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .unwrap()
        .parse::<usize>()
        .unwrap();
    let mut bytes = vec![0; size];
    stream.read_exact(&mut bytes).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

enum Scenario {
    RejectThenLoseReply,
    Outage,
}

async fn serve(
    listener: TcpListener,
    mut stop: oneshot::Receiver<()>,
    scenario: Scenario,
) -> (Vec<Value>, HashMap<String, Value>) {
    let mut requests = Vec::new();
    let mut decisions = HashMap::new();
    loop {
        let (mut stream, _) = tokio::select! {
            _ = &mut stop => break,
            connection = listener.accept() => connection.unwrap(),
        };
        let claim = read_claim(&mut stream).await;
        let key = claim["idempotency_key"].as_str().unwrap().to_owned();
        let claim_type = claim["claim_type"].as_str().unwrap().to_owned();
        let user_id = claim["user_id"].as_str().unwrap().to_owned();
        requests.push(claim);
        let error = match (&scenario, requests.len()) {
            (Scenario::RejectThenLoseReply, 1) => Some("422 Rejected"),
            (Scenario::Outage, 1..=9) => Some("503 Service Unavailable"),
            _ => None,
        };
        if let Some(status) = error {
            let response =
                format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            stream.write_all(response.as_bytes()).await.unwrap();
            continue;
        }
        let receipt = decisions.len() + 1;
        let decision = decisions.entry(key.clone()).or_insert_with(|| {
            if claim_type == "SPLIT_INVALIDATED" {
                json!({
                    "idempotency_key": key,
                    "user_id": user_id,
                    "granted": true,
                    "decision_code": "SPLIT_INVALIDATED",
                    "awarded_score": 0.0,
                    "matched_quote_id": Value::Null,
                    "ledger_event_id": Value::Null,
                    "receipt": receipt,
                })
            } else {
                json!({
                    "idempotency_key": key,
                    "user_id": user_id,
                    "granted": true,
                    "decision_code": "GRANTED_REALTIME",
                    "awarded_score": 1.0,
                    "matched_quote_id": Value::Null,
                    "ledger_event_id": format!("led_{receipt}"),
                    "receipt": receipt,
                })
            }
        });
        if matches!(scenario, Scenario::RejectThenLoseReply) && requests.len() == 3 {
            // Recovery reached the remote ledger, but the reply was lost.
            continue;
        }
        let body = decision.to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    }
    (requests, decisions)
}

#[tokio::test]
async fn pg_points_park_then_replay_preserves_payload_order_and_acknowledgements() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let schema = test_schema::create_and_migrate(&dsn, "points_delivery").await;
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    let db = pool.pool();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (stop, done) = oneshot::channel();
    let server = tokio::spawn(serve(listener, done, Scenario::RejectThenLoseReply));
    let runtime = PointsRuntime::new(
        Arc::new(PgRepositories::new(pool.clone())),
        ScoringMode::Microservice,
        Some(PointsServiceClient::new(&url, "test".into()).unwrap()),
    );
    sqlx::query(
        r#"INSERT INTO points_claim_outbox
           (claim_type,task_id,node_id,node_version,member_id,difficulty,settled_at,
            extra_evidence,wire_key_version,attempts) VALUES
           ('PROOF_SOLVED','t','leaf',1,'alice','normal',1,'{"subtree_path":[]}',2,0),
           ('SPLIT_INVALIDATED','t','root',1,'bob','normal',2,
            '{"reason":"REPLAN","root_budget_difficulty":"normal"}',3,0),
           ('PROOF_SOLVED','t','root',2,'carol','normal',3,'{"subtree_path":[]}',2,0)"#,
    )
    .execute(db)
    .await
    .unwrap();
    runtime.flush_claims().await.unwrap();
    let parked: bool = sqlx::query_scalar(
        "SELECT parked_at IS NOT NULL FROM points_claim_outbox WHERE node_id='leaf'",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert!(parked);
    let expire = "UPDATE points_claim_outbox SET retry_at=now() WHERE node_id='leaf'";
    sqlx::query(expire).execute(db).await.unwrap();
    runtime.flush_claims().await.unwrap();
    sqlx::query(
        "INSERT INTO points_claim_outbox
         (claim_type,task_id,node_id,node_version,member_id,difficulty,settled_at)
         VALUES ('PROOF_SOLVED','other','independent',1,'dan','normal',4)",
    )
    .execute(db)
    .await
    .unwrap();
    runtime.flush_claims().await.unwrap();
    let statuses: Vec<(String, bool, bool)> = sqlx::query_as(
        "SELECT member_id, parked_at IS NOT NULL, delivered_at IS NOT NULL
         FROM points_claim_outbox ORDER BY event_id",
    )
    .fetch_all(db)
    .await
    .unwrap();
    assert_eq!(
        statuses,
        [
            ("alice".to_owned(), true, false),
            ("bob".to_owned(), false, false),
            ("carol".to_owned(), false, false),
            ("dan".to_owned(), false, true),
        ]
    );

    // Operator has confirmed that the original key is absent upstream.
    sqlx::query(
        "UPDATE points_claim_outbox SET parked_at=NULL, retry_at=now()
         WHERE node_id='leaf' AND parked_at IS NOT NULL",
    )
    .execute(db)
    .await
    .unwrap();
    runtime.flush_claims().await.unwrap();
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM points_claim_outbox WHERE task_id='t' AND delivered_at IS NULL",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(pending, 3);
    sqlx::query(expire).execute(db).await.unwrap();
    runtime.flush_claims().await.unwrap();

    stop.send(()).unwrap();
    let (requests, decisions) = server.await.unwrap();
    let members: Vec<_> = requests
        .iter()
        .map(|r| r["user_id"].as_str().unwrap())
        .collect();
    assert_eq!(members, ["alice", "dan", "alice", "alice", "bob", "carol"]);
    assert_eq!(requests[0], requests[2]);
    assert_eq!(requests[2], requests[3]);
    assert_eq!(requests[4]["reason"], "REPLAN");
    assert_eq!(decisions.len(), 4);
    let signed: Vec<Value> = sqlx::query_scalar(
        "SELECT decision FROM points_claim_outbox
         WHERE delivered_at IS NOT NULL AND parked_at IS NULL ORDER BY event_id",
    )
    .fetch_all(db)
    .await
    .unwrap();
    assert_eq!(signed.len(), 4);
    for (decision, index) in signed.iter().zip([0_usize, 4, 5, 1]) {
        let key = requests[index]["idempotency_key"].as_str().unwrap();
        assert_eq!(decision, &decisions[key]);
    }
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}

#[tokio::test]
async fn pg_points_legacy_claim_recovers_after_nine_503s_without_operator_reset() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let schema = test_schema::create_and_migrate(&dsn, "points_outage").await;
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    let db = pool.pool();
    let enabled: bool = sqlx::query_scalar("SELECT enabled FROM points_subtree_policy")
        .fetch_one(db)
        .await
        .unwrap();
    assert!(!enabled);
    sqlx::query(
        "INSERT INTO points_claim_outbox
         (claim_type,task_id,node_id,node_version,member_id,difficulty,settled_at)
         VALUES ('PROOF_SOLVED','t','leaf',1,'alice','normal',1)",
    )
    .execute(db)
    .await
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (stop, done) = oneshot::channel();
    let server = tokio::spawn(serve(listener, done, Scenario::Outage));
    // Advance only the retry clock. A fresh writer skips the process-local breaker wait.
    for attempt in 1..=11 {
        sqlx::query("UPDATE points_claim_outbox SET retry_at=now() WHERE delivered_at IS NULL")
            .execute(db)
            .await
            .unwrap();
        let writer = PointsRuntime::new(
            Arc::new(PgRepositories::new(pool.clone())),
            ScoringMode::Microservice,
            Some(PointsServiceClient::new(&url, "test".into()).unwrap()),
        );
        writer.flush_claims().await.unwrap();
        let status: (bool, bool) = sqlx::query_as(
            "SELECT parked_at IS NOT NULL, delivered_at IS NOT NULL FROM points_claim_outbox",
        )
        .fetch_one(db)
        .await
        .unwrap();
        assert_eq!(status, (false, attempt >= 10));
    }
    stop.send(()).unwrap();
    let (requests, decisions) = server.await.unwrap();
    assert_eq!(requests.len(), 10);
    assert!(requests.iter().all(|payload| payload == &requests[0]));
    let key = "pm-host:v2:PROOF_SOLVED:1:t:4:leaf:1";
    assert_eq!(requests[0]["idempotency_key"], key);
    assert_eq!(decisions.len(), 1);
    let signed: Vec<Value> = sqlx::query_scalar(
        "SELECT decision FROM points_claim_outbox WHERE delivered_at IS NOT NULL",
    )
    .fetch_all(db)
    .await
    .unwrap();
    assert_eq!(signed, [decisions[key].clone()]);
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
