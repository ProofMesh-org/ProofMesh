//! Exercise the public MCP contract using a released compatibility Host and the current pm-host.
use reqwest::{redirect::Policy, Client, StatusCode};
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use std::{
    env,
    error::Error,
    net::TcpListener,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    net::TcpStream,
    process::{Child, Command},
    time::{sleep, timeout},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const USAGE: &str = "usage: check-summary-compat PM_HOST [COMPAT_HOST_CHECKOUT]";
const STARTUP: Duration = Duration::from_secs(15);

fn nonce(bytes: usize) -> Result<String> {
    let mut random = vec![0; bytes];
    getrandom::getrandom(&mut random).map_err(|e| format!("fixture randomness: {e}"))?;
    Ok(hex::encode(random))
}

fn available_port() -> Result<u16> {
    Ok(TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port())
}

async fn start(mut cmd: Command, port: u16, name: &str) -> Result<Child> {
    let mut child = cmd
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .spawn()
        .map_err(|e| format!("start {name}: {e}"))?;
    timeout(STARTUP, async {
        loop {
            if let Some(status) = child.try_wait()? {
                return Err(format!("{name} exited during startup ({status})").into());
            }
            if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                return Ok::<(), Box<dyn Error>>(());
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| format!("{name} did not listen within {STARTUP:?}"))??;
    Ok(child)
}

struct Host<'a> {
    name: &'a str,
    url: String,
    token: &'a str,
    http: &'a Client,
}

impl Host<'_> {
    async fn post(&self, path: &str, body: &Value, expected: StatusCode) -> Result<Value> {
        let response = self
            .http
            .post(format!("{}{path}", self.url))
            .bearer_auth(self.token)
            .json(body)
            .send()
            .await?;
        if response.status() != expected {
            return Err(format!(
                "{} {path}: expected HTTP {expected}, got {}",
                self.name,
                response.status()
            )
            .into());
        }
        Ok(response.json().await?)
    }

    async fn call(&self, tool: &str, args: Value) -> Result<Value> {
        let body = json!({"jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{"name":tool,"arguments":args}});
        let reply = self.post("/mcp", &body, StatusCode::OK).await?;
        parse_tool_result(&reply).map_err(|err| format!("{} {tool}: {err}", self.name).into())
    }

    async fn check_summary(&self, phase: &str, open: i64, paused: i64) -> Result<()> {
        let summary = self
            .call("get_task_summary", json!({"task_id":"contract"}))
            .await?;
        check_counts(&summary, open, paused)
            .map_err(|err| format!("{} {phase}: {err}", self.name).into())
    }
}

fn parse_tool_result(reply: &Value) -> Result<Value> {
    if reply.get("error").is_some() {
        return Err("JSON-RPC error".into());
    }
    if reply.pointer("/result/isError").and_then(Value::as_bool) != Some(false) {
        return Err("expected result.isError=false".into());
    }
    let text = reply
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .ok_or("expected result.content[0].text")?;
    Ok(serde_json::from_str(text)?)
}

fn check_counts(summary: &Value, open: i64, paused: i64) -> Result<()> {
    for (field, expected) in [("/counts/OPEN", open), ("/paused_count", paused)] {
        let actual = summary.pointer(field);
        if actual.and_then(Value::as_i64) != Some(expected) {
            return Err(format!(
                "{field}: expected {expected}, got {}",
                actual.map_or("missing".into(), Value::to_string)
            )
            .into());
        }
    }
    Ok(())
}

async fn exercise(reference: &Host<'_>, current: &Host<'_>) -> Result<()> {
    for host in [reference, current] {
        host.check_summary("before dispatch pause", 1, 0).await?;
    }
    let pause = json!({
        "node_ids": ["root"], "paused": true,
        "reason": "summary contract", "category": "MANUAL",
    });
    current.call("set_node_dispatch", pause).await?;
    for host in [reference, current] {
        host.check_summary("after dispatch pause", 0, 1).await?;
        let detail = host
            .call(
                "get_task_summary",
                json!({"task_id":"contract", "node_id":"root"}),
            )
            .await?;
        for (field, expected) in [("/node/node_id", "root"), ("/node/status", "OPEN")] {
            if detail.pointer(field).and_then(Value::as_str) != Some(expected) {
                return Err(
                    format!("{} node detail {field}: expected {expected}", host.name).into(),
                );
            }
        }
    }
    Ok(())
}

fn host_command(exe: &Path, dsn: &str, schema: &str) -> Command {
    let mut cmd = Command::new(exe);
    // The fixture supplies its own auth, routing and schema. Ignore operator settings.
    for (key, _) in env::vars_os() {
        if key.to_string_lossy().starts_with("PROOFMESH_") {
            cmd.env_remove(key);
        }
    }
    cmd.env("PROOFMESH_DATABASE_URL", dsn)
        .env("PROOFMESH_DB_SCHEMA", schema);
    cmd
}

async fn run_hosts(binary: &Path, checkout: &Path, dsn: &str, schema: &str) -> Result<()> {
    let token = nonce(32)?;
    let http = Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(Policy::none())
        .build()?;
    let port = available_port()?;
    let reference = Host {
        name: "Python fallback",
        url: format!("http://127.0.0.1:{port}"),
        token: &token,
        http: &http,
    };
    let python = env::var_os("PROOFMESH_TEST_PYTHON").unwrap_or_else(|| "python3".into());
    let mut legacy = host_command(Path::new(&python), dsn, schema);
    legacy
        .current_dir(checkout)
        .env_remove("PYTHONPATH")
        .env("PROOFMESH_TOKEN", &token)
        .args([
            "-B",
            "-m",
            "proofmesh.server",
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--verifier-backend",
            "mock",
            "--no-auto-discover",
        ]);
    let mut upstream = start(legacy, port, reference.name).await?;
    let outcome = run_current(binary, dsn, schema, &reference).await;
    upstream.kill().await?;
    outcome
}

async fn run_current(binary: &Path, dsn: &str, schema: &str, reference: &Host<'_>) -> Result<()> {
    let seed = json!({
        "module_name": "Conjectures.Demo.Summary",
        "frozen_statement": "True",
        "task_id": "contract",
        "root_node_id": "root",
    });
    reference
        .post("/api/tasks", &seed, StatusCode::CREATED)
        .await?;

    let mut migrate = host_command(binary, dsn, schema);
    let status = timeout(
        Duration::from_secs(60),
        migrate.arg("--migrate").kill_on_drop(true).status(),
    )
    .await
    .map_err(|_| "pm-host --migrate timed out")??;
    if !status.success() {
        return Err(format!("pm-host --migrate exited with {status}").into());
    }

    let port = available_port()?;
    let current = Host {
        name: "pm-host",
        url: format!("http://127.0.0.1:{port}"),
        token: reference.token,
        http: reference.http,
    };
    let mut cmd = host_command(binary, dsn, schema);
    cmd.env("PROOFMESH_RUST_BIND", format!("127.0.0.1:{port}"))
        .env("PROOFMESH_RUST_ROUTES", "mcp")
        .env("PROOFMESH_RUST_HOST_TOKEN", reference.token)
        .env("PROOFMESH_RUST_BACKGROUND_TASKS", "0")
        .env("PROOFMESH_FALLBACK_UPSTREAM", &reference.url);
    let mut host = start(cmd, port, current.name).await?;
    let outcome = exercise(reference, &current).await;
    host.kill().await?;
    outcome
}

async fn run() -> Result<(PathBuf, PathBuf)> {
    let mut args = env::args_os().skip(1);
    let bin = args.next().ok_or(USAGE)?;
    let checkout = PathBuf::from(args.next().unwrap_or_else(|| ".compat-host".into()));
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    let binary = Path::new(&bin)
        .canonicalize()
        .map_err(|e| format!("pm-host path: {e}"))?;
    if !checkout.join("proofmesh/server.py").is_file() {
        return Err("compatibility checkout must contain proofmesh/server.py".into());
    }
    let dsn = env::var("PROOFMESH_DATABASE_URL")
        .or_else(|_| env::var("DATABASE_URL"))
        .map_err(|_| "PROOFMESH_DATABASE_URL is required")?;
    let db = PgPoolOptions::new()
        .max_connections(1)
        .connect(&dsn)
        .await?;
    let schema = format!("pm_summary_{}", nonce(12)?);
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&db)
        .await?;
    let result = run_hosts(&binary, &checkout, &dsn, &schema).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&db)
        .await?;
    result?;
    Ok((binary, checkout))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    match run().await {
        Ok((binary, checkout)) => {
            println!("PASS get_task_summary via pm-host and Python fallback");
            let trace = env::var_os("PROOFMESH_EXPLORATION_TRACE").map(PathBuf::from);
            match pm_tools::exploration_drill::run(pm_tools::exploration_drill::DrillOptions {
                pm_host: binary,
                compat_checkout: checkout,
                trace,
            })
            .await
            {
                Ok(summary) => println!("{summary}"),
                Err(error) => {
                    eprintln!("check-summary-compat: exploration handoff drill failed: {error}");
                    return std::process::ExitCode::FAILURE;
                }
            }
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("check-summary-compat: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_counts_and_reports_the_incompatible_field() {
        let good = json!({"counts":{"OPEN":0}, "paused_count":1});
        check_counts(&good, 0, 1).unwrap();
        for bad in [
            json!({"counts":{"OPEN":0}}),
            json!({"counts":{"OPEN":0},"paused_count":0}),
        ] {
            assert!(check_counts(&bad, 0, 1)
                .unwrap_err()
                .to_string()
                .contains("/paused_count"));
        }
        assert!(check_counts(&good, 1, 1)
            .unwrap_err()
            .to_string()
            .contains("/counts/OPEN"));
    }

    #[test]
    fn rejects_errors_and_malformed_tool_content() {
        for bad in [
            json!({"error":{}}),
            json!({"result":{"isError":true}}),
            json!({"result":{"isError":false,"content":[]}}),
            json!({"result":{"isError":false,"content":[{"text":"bad JSON"}]}}),
        ] {
            assert!(parse_tool_result(&bad).is_err());
        }
    }
}
