use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    process::Command,
    thread,
};

fn reply(mut stream: std::net::TcpStream, status: u16, body: Value) {
    let text = body.to_string();
    write!(stream,"HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",text.len()).unwrap();
}
fn read(listener: &TcpListener) -> (String, Value, std::net::TcpStream) {
    let (stream, _) = listener.accept().unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let path = line.split_whitespace().nth(1).unwrap().to_owned();
    let mut len = 0;
    loop {
        line.clear();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().unwrap();
            }
        }
    }
    let mut body = vec![0; len];
    std::io::Read::read_exact(&mut reader, &mut body).unwrap();
    (
        path,
        serde_json::from_slice(&body).unwrap_or(Value::Null),
        reader.into_inner(),
    )
}
#[test]
fn loopback_probe_reports_three_answers_without_execution() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (path, body, s) = read(&listener);
        assert!(path.ends_with("/heartbeat"));
        assert_eq!(body["backend"], "lean");
        assert_eq!(body["capabilities"]["only_own"], true);
        reply(s, 200, serde_json::json!({"ok":true}));
        let (path, _, s) = read(&listener);
        assert!(path.contains("/admission?worker_id=probe-worker&tier=basic"));
        reply(
            s,
            200,
            serde_json::json!({"baseline_id":"fixture","session_seconds":60,"probes":{"L1":["Lean"]}}),
        );
        let (path, body, s) = read(&listener);
        assert!(path.ends_with("/jobs/claim"));
        assert_eq!(body["only_own"], true);
        assert_eq!(body["kinds"], serde_json::json!(["L1"]));
        assert_eq!(body["classes"], serde_json::json!(["SHORT"]));
        reply(s, 200, serde_json::json!({"job":null}));
    });
    let output = Command::new(env!("CARGO_BIN_EXE_pm-worker"))
        .args([
            "--probe-host",
            "--url",
            &format!("http://{addr}/prefix"),
            "--worker-id",
            "probe-worker",
        ])
        .env("PROOFMESH_TOKEN", "synthetic-token")
        .output()
        .unwrap();
    server.join().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ok"], true);
    assert_eq!(report["probe"], "host_compatibility");
    assert_eq!(report["steps"]["claim"]["claimed_job"], false);
    assert!(!output
        .stdout
        .windows(b"synthetic-token".len())
        .any(|x| x == b"synthetic-token"));
}
#[test]
fn probe_requires_explicit_loopback_and_token() {
    for (args, token) in [
        (
            [
                "--probe-host",
                "--url",
                "http://example.invalid",
                "--worker-id",
                "worker",
            ],
            Some("fixture"),
        ),
        (
            [
                "--probe-host",
                "--url",
                "http://127.0.0.1:1",
                "--worker-id",
                "worker",
            ],
            None,
        ),
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pm-worker"));
        cmd.args(args).env_remove("PROOFMESH_TOKEN");
        if let Some(token) = token {
            cmd.env("PROOFMESH_TOKEN", token);
        }
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(2));
    }
}

#[test]
fn failed_heartbeat_still_probes_admission_and_claim_without_showing_job_or_error_body() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (_, _, s) = read(&listener);
        reply(s, 400, serde_json::json!({"error":"synthetic-token"}));
        let (_, _, s) = read(&listener);
        reply(
            s,
            200,
            serde_json::json!({"admission_challenge":"private-challenge"}),
        );
        let (_, _, s) = read(&listener);
        reply(
            s,
            200,
            serde_json::json!({"job":{"job_id":"fixture-job","source":"private-proof"}}),
        );
    });
    let out = Command::new(env!("CARGO_BIN_EXE_pm-worker"))
        .args([
            "--probe-host",
            "--worker-id",
            "probe-worker",
            "--url",
            &format!("http://{addr}"),
        ])
        .env("PROOFMESH_TOKEN", "synthetic-token")
        .output()
        .unwrap();
    server.join().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["steps"]["heartbeat"]["http_status"], 400);
    assert_eq!(report["steps"]["claim"]["job_id"], "fixture-job");
    for private in ["synthetic-token", "private-proof", "private-challenge"] {
        assert!(!String::from_utf8_lossy(&out.stdout).contains(private));
    }
}
#[test]
fn retired_heartbeat_suppresses_claim() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (_, _, s) = read(&listener);
        reply(s, 200, serde_json::json!({"selfcheck_retired":true}));
        let (_, _, s) = read(&listener);
        reply(s, 200, serde_json::json!({}));
    });
    let out = Command::new(env!("CARGO_BIN_EXE_pm-worker"))
        .args([
            "--probe-host",
            "--worker-id",
            "probe-worker",
            "--url",
            &format!("http://{addr}"),
        ])
        .env("PROOFMESH_TOKEN", "fixture-token")
        .output()
        .unwrap();
    server.join().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        report["steps"]["claim"]["error"],
        "retired instance cannot claim"
    );
}
#[test]
fn version_matches_workspace_worker_without_credentials() {
    let out = Command::new(env!("CARGO_BIN_EXE_pm-worker"))
        .arg("--version")
        .env_remove("PROOFMESH_TOKEN")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        env!("CARGO_PKG_VERSION")
    );
}
