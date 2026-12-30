//! Run against a disposable PG16 instance in the native suite.
use reqwest::{redirect::Policy, Client};
use serde_json::{json, Value};
use sqlx::Connection;
use sqlx::PgConnection;
use std::{env, net::TcpListener, path::Path, time::Duration};
use tokio::{
    process::Command,
    time::{sleep, timeout},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

async fn smoke(binary: &Path, dsn: &str, schema: &str) -> Result<()> {
    let command = || {
        let mut cmd = Command::new(binary);
        cmd.env_clear()
            .env("PROOFMESH_DATABASE_URL", dsn)
            .env("PROOFMESH_RUST_PG_SCHEMA", schema)
            .kill_on_drop(true);
        cmd
    };
    if !command().arg("--migrate").status().await?.success() {
        return Err("pm-host migration failed".into());
    }
    let addr = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    let base = format!("http://{addr}");
    let mut host = command()
        .env("PROOFMESH_RUST_BIND", addr.to_string())
        .env("PROOFMESH_CAPABILITIES", "runtime,health,mcp")
        .env("PROOFMESH_RUST_PUBLIC_DASHBOARD", "1")
        .env("PROOFMESH_RUST_BACKGROUND_TASKS", "0")
        .env("PROOFMESH_RUST_BACKEND", "mock")
        .env("RUST_LOG", "warn")
        .spawn()?;
    loop {
        if let Some(status) = host.try_wait()? {
            return Err(format!("Host exited during startup: {status}").into());
        }
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            break;
        }
        sleep(Duration::from_millis(50)).await;
    }
    let client = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(3))
        .build()?;
    for (path, status, expected) in [
        (
            "/api/runtime",
            200,
            json!({"service":pm_domain::SERVICE_NAME,"version":pm_domain::HOST_VERSION}),
        ),
        ("/api/health", 401, json!({"error":"bearer token required"})),
        (
            "/.well-known/oauth-protected-resource",
            404,
            json!({"error":"route_not_taken_over"}),
        ),
        (
            "/auth/github/session",
            404,
            json!({"error":"GitHub login is disabled"}),
        ),
    ] {
        let response = client.get(format!("{base}{path}")).send().await?;
        if response.status().as_u16() != status {
            return Err(format!("{path}: expected {status}, got {}", response.status()).into());
        }
        let body: Value = response.json().await?;
        for (key, value) in expected.as_object().unwrap() {
            if body[key] != *value {
                return Err(format!("{path}: unexpected {key}").into());
            }
        }
        println!("GET {path} {status} OK");
    }
    let retired = client
        .post(format!("{base}/api/verifiers/heartbeat"))
        .json(&json!({}))
        .send()
        .await?;
    if retired.status().as_u16() != 404 {
        return Err(format!(
            "POST /api/verifiers/heartbeat: expected 404, got {}",
            retired.status()
        )
        .into());
    }
    if !retired
        .headers()
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("pm-"))
    {
        return Err("POST /api/verifiers/heartbeat: missing pm-host X-Request-Id header".into());
    }
    let retired_body: Value = retired.json().await?;
    if retired_body["error"] != json!("route_retired")
        || !retired_body["message"]
            .as_str()
            .is_some_and(|message| message.contains("ProofMesh-Verifier"))
    {
        return Err("POST /api/verifiers/heartbeat: unexpected error body".into());
    }
    println!("POST /api/verifiers/heartbeat 404 OK");
    host.kill().await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let binary = env::args_os()
        .nth(1)
        .ok_or("usage: native-host-smoke HOST_BINARY")?;
    let dsn = env::var("PROOFMESH_DATABASE_URL")?;
    let mut nonce = [0; 12];
    getrandom::getrandom(&mut nonce).map_err(|_| "missing randomness")?;
    let schema = format!("pm_smoke_{}", hex::encode(nonce));
    let mut db = PgConnection::connect(&dsn).await?;
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&mut db)
        .await?;
    let result = timeout(
        Duration::from_secs(45),
        smoke(Path::new(&binary), &dsn, &schema),
    )
    .await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&mut db)
        .await?;
    result?
}
