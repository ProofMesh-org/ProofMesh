use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    process::Command,
    thread,
};

#[cfg(target_os = "linux")]
mod startup;

fn worker_binary() -> std::path::PathBuf {
    std::env::var_os("PM_NATIVE_TEST_DIR")
        .map(|dir| std::path::Path::new(&dir).join("pm-worker"))
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_pm-worker").into())
}

fn reply(mut stream: std::net::TcpStream, status: u16, body: Value) {
    let text = body.to_string();
    write!(stream,"HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",text.len()).unwrap();
}
fn read(listener: &TcpListener) -> (String, Value, std::net::TcpStream) {
    use std::time::{Duration, Instant};
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                return read_stream(stream);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for Worker probe"
                );
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("probe listener failed: {e}"),
        }
    }
}
fn read_stream(stream: std::net::TcpStream) -> (String, Value, std::net::TcpStream) {
    read_request(stream, None)
}
fn read_request(
    stream: std::net::TcpStream,
    expected_auth: Option<&str>,
) -> (String, Value, std::net::TcpStream) {
    let mut authorized = false;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let path = line.split_whitespace().nth(1).unwrap().to_owned();
    if path.starts_with("/api/verifiers/admission?") {
        assert!(line.starts_with("GET "));
    }
    let mut len = 0;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("authorization") && expected_auth.is_some() {
                assert!(!authorized && Some(v.trim()) == expected_auth);
                authorized = true;
            }
            if k.eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().unwrap();
            }
        }
    }
    assert_eq!(authorized, expected_auth.is_some());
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
    let output = Command::new(worker_binary())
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
        let mut cmd = Command::new(worker_binary());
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
    let out = Command::new(worker_binary())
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
    let out = Command::new(worker_binary())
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
    let out = Command::new(worker_binary())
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

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires PM_WORKER_BINARY, PM_EXECUTOR_LEAN_BIN; runs without Python"]
fn personal_process_registration_to_receipt() {
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::{
        env, fs,
        os::unix::fs::{DirBuilderExt, PermissionsExt},
        path::PathBuf,
        time::{Duration, Instant},
    };
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let state = dir.join("state");
    let project = dir.join("project");
    let token = dir.join("token");
    fs::create_dir(&project).unwrap();
    fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
    fs::write(&token, "private-fixture").unwrap();
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
    let bin = PathBuf::from(env::var_os("PM_EXECUTOR_LEAN_BIN").unwrap());
    let worker = env::var_os("PM_WORKER_BINARY").unwrap();
    let pin = "leanprover/lean4:v4.36.0";
    let revision = "a".repeat(40);
    fs::write(project.join("lean-toolchain"), pin).unwrap();
    fs::write(project.join(".proofmesh-revision"), &revision).unwrap();
    fs::write(
        project.join("lakefile.toml"),
        "name = 'fixture'\nversion = '0.0.1'\n",
    )
    .unwrap();
    assert!(Command::new(bin.join("lake"))
        .arg("update")
        .current_dir(&project)
        .status()
        .unwrap()
        .success());
    let digest = format!(
        "{:x}",
        Sha256::digest(fs::read(project.join("lake-manifest.json")).unwrap())
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let command = |once: bool| {
        let mut c = Command::new(&worker);
        if once {
            c.args(["--personal", "--once"]);
        } else {
            c.arg("--personal");
        }
        c.env_clear()
            .env("PROOFMESH_WORKER_MODE", "isolated-personal")
            .env("PROOFMESH_URL", &url)
            .env("PROOFMESH_WORKER_ID", "fixture")
            .env("PROOFMESH_WORKER_STATE", &state)
            .env("PROOFMESH_TOKEN_FILE", &token)
            .env("PROOFMESH_LEAN_PROJECT", &project)
            .env("PROOFMESH_LEAN_BIN", &bin)
            .env("PROOFMESH_LEAN_TOOLCHAIN", pin)
            .env("PROOFMESH_LAKE_MANIFEST_SHA256", &digest)
            .env("PROOFMESH_PROJECT_REVISION", &revision);
        c
    };
    for (epoch, expected) in [
        (1, "confirmed"),
        (1, "already_confirmed"),
        (2, "confirmed"),
        (2, "already_confirmed"),
        (3, "unconfirmed"),
    ] {
        let daemon = epoch == 1 && expected == "confirmed";
        let mut c = command(!daemon);
        let mut child = c
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut calls = Vec::new();
        let id = "b".repeat(32);
        let mut instance = None;
        let mut retried = false;
        let mut stopped = false;
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("worker timeout {calls:?}");
            }
            let (conn, _) = match listener.accept() {
                Ok(x) => x,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let (path, body, conn) = read_stream(conn);
            calls.push(path.clone());
            match path.as_str() {
                "/api/verifiers/heartbeat" => {
                    let caps = &body["capabilities"];
                    assert_eq!(caps["only_own"], true);
                    assert_eq!(caps["kinds"], json!(["L1"]));
                    let mut response = json!({"ok":true,"worker_id":"fixture","protocol_version":1,"effective_kinds":["L1"],"selfcheck_generation":1});
                    let current = caps["selfcheck_instance"].as_str().unwrap();
                    assert_eq!(instance.get_or_insert_with(|| current.to_owned()), current);
                    if daemon && !retried {
                        retried = true;
                        calls.pop();
                        reply(conn, 503, json!({"ok":false}));
                        continue;
                    }
                    if daemon && calls.len() == 5 {
                        // Terminate while the next heartbeat is outstanding. Even a
                        // healthy confirmation must not allow another claim.
                        assert!(caps["selfcheck"]["result"].is_null());
                        response["health_status"] = json!("HEALTHY");
                        response["selfcheck_confirmed"] = json!(id);
                        // SAFETY: the child is still waiting on this connection.
                        assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
                        stopped = true;
                    } else if calls.len() == 1 {
                        response["health_status"] = json!("SELFCHECK_PENDING");
                        response["selfcheck_challenge"] = json!({"id":id,"environments":{"L1":{"instance":caps["selfcheck_instance"],"environment_id":caps["local_environment_id"],"backend":"lean","sandbox":"none","toolchain":pin,"imports":["Lean"]}}});
                    } else {
                        let result = &caps["selfcheck"]["result"];
                        assert_eq!(result["id"], id);
                        assert_eq!(result["checks"]["L1"]["ok"], true, "{result}");
                        assert_eq!(result["checks"]["L1"]["lean_version"], "4.36.0");
                        response["health_status"] = json!("HEALTHY");
                        response["selfcheck_accepted"] = json!(id);
                    }
                    reply(conn, 200, response);
                }
                "/api/verifiers/jobs/claim" => {
                    assert_eq!(body["only_own"], true);
                    assert_eq!(body["classes"], json!(["SHORT"]));
                    assert_eq!(calls.len(), 3);
                    let mut job = json!(pm_domain::ClaimedVerificationJob {
                        worker_id: "fixture".into(),
                        job_id: "sample".into(),
                        kind: "L1".into(),
                        job_class: "SHORT".into(),
                        memory_tier: "8g".into(),
                        trust_tier: "DRAFT".into(),
                        backend: "lean".into(),
                        source: "theorem goal : True := by trivial".into(),
                        expected_signature: Some("theorem goal : True".into()),
                        lease_epoch: epoch,
                        lease_expires_at: 1000.,
                        ..Default::default()
                    });
                    job["lease_ttl"] = json!(90);
                    if epoch == 2 {
                        job["required_modules"] = json!([null]);
                    }
                    reply(conn, 200, json!({"job":job}));
                }
                "/api/verifiers/jobs/sample/complete" => {
                    assert_eq!(body["lease_epoch"], epoch);
                    if epoch == 2 {
                        assert_eq!(body["result"]["ok"], false);
                        assert_eq!(body["result"]["compiler_checked"], false);
                        assert_eq!(body["result"]["execution_class"], "TRANSPORT");
                        assert_eq!(body["result"]["retryable"], true);
                        assert_eq!(body["result"]["counts_toward_job_outcome"], false);
                        assert_eq!(body["environment_verified"], false);
                        assert!(body["result"]["diagnostic"]
                            .as_str()
                            .unwrap()
                            .contains("required_modules"));
                        reply(conn, 200, json!({"ok":true}));
                        continue;
                    }
                    assert_eq!(body["result"]["ok"], true);
                    assert_eq!(body["result"]["compiler_checked"], true);
                    assert_eq!(
                        body["result"]["verifiable_fact"],
                        "Lean compiled the frozen theorem"
                    );
                    if expected == "unconfirmed" {
                        drop(conn);
                    } else {
                        reply(conn, 200, json!({"ok":true}));
                    }
                }
                _ => panic!("unexpected worker request"),
            }
        }
        let out = child.wait_with_output().unwrap();
        assert_eq!(
            out.status.success(),
            expected != "unconfirmed",
            "{calls:?} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            calls.len(),
            if daemon {
                assert!(stopped && retried);
                5
            } else if expected == "already_confirmed" {
                3
            } else {
                4
            }
        );
        if out.status.success() {
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), expected);
        }
    }
    let restart = command(true).output().unwrap();
    assert!(!restart.status.success());
    assert!(String::from_utf8_lossy(&restart.stderr).contains("unconfirmed"));
    assert!(listener.accept().is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn native_bundle_matches_running_binary_and_rejects_scope_expansion() {
    use sha2::{Digest, Sha256};
    let path = worker_binary();
    let out = Command::new(&path)
        .env_clear()
        .arg("--bundle-info")
        .output()
        .unwrap();
    assert!(out.status.success());
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(doc["schema"], 2);
    assert_eq!(doc["architecture"], std::env::consts::ARCH);
    assert_eq!(doc["worker_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(doc["runtime"]["only_own"], true);
    assert_eq!(doc["files"]["pm-worker"]["size"], bytes.len());
    assert_eq!(
        doc["files"]["pm-worker"]["sha256"],
        format!("{:x}", Sha256::digest(bytes))
    );
    for args in [
        ["--tier", "heavy"],
        ["--backend", "mock"],
        ["--once", "--once"],
        ["--token", "secret-canary"],
    ] {
        let out = Command::new(&path)
            .env_clear()
            .arg("--personal")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(!String::from_utf8_lossy(&out.stderr).contains("secret-canary"));
    }
}

#[test]
fn probe_binds_heartbeat_instance_and_reports_each_failed_step() {
    use serde_json::json;
    for (admission, claim, retired) in [
        (200, 200, false),
        (404, 200, false),
        (200, 400, false),
        (200, 403, false),
        (200, 200, true),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (path, body, conn) = read(&listener);
            assert_eq!(path, "/api/verifiers/heartbeat");
            let instance = body["capabilities"]["selfcheck_instance"].as_str().unwrap();
            assert!(!instance.is_empty());
            reply(conn, 200, json!({"selfcheck_generation":1}));
            let (path, _, conn) = read(&listener);
            assert!(path.starts_with("/api/verifiers/admission?"));
            reply(
                conn,
                admission,
                json!({"baseline_id":"fixture-token","probes":{"private":[]}}),
            );
            let (path, body, conn) = read(&listener);
            assert_eq!(path, "/api/verifiers/jobs/claim");
            assert_eq!(body["instance_id"], instance);
            assert_eq!(body["wait_seconds"], 0);
            reply(
                conn,
                claim,
                json!({"job":{"job_id":"sample","source":"private-source"},"selfcheck_retired":retired}),
            );
        });
        let out = Command::new(worker_binary())
            .args([
                "--probe-host",
                "--worker-id",
                "fixture",
                "--url",
                &format!("http://{addr}"),
            ])
            .env("PROOFMESH_TOKEN", "fixture-token")
            .output()
            .unwrap();
        server.join().unwrap();
        let success = admission == 200 && claim == 200 && !retired;
        assert_eq!(out.status.code(), Some(i32::from(!success)));
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["ok"], success);
        assert_eq!(report["steps"]["heartbeat"]["ok"], true);
        assert_eq!(report["steps"]["admission"]["ok"], admission == 200);
        assert_eq!(report["steps"]["claim"]["ok"], claim == 200 && !retired);
        if admission != 200 {
            assert_eq!(report["steps"]["admission"]["http_status"], admission);
        }
        if claim != 200 {
            assert_eq!(report["steps"]["claim"]["http_status"], claim);
        }
        if success {
            assert_eq!(report["steps"]["claim"]["claimed_job"], true);
        }
        for private in ["fixture-token", "private-source"] {
            assert!(!String::from_utf8_lossy(&out.stdout).contains(private));
            assert!(!String::from_utf8_lossy(&out.stderr).contains(private));
        }
    }
}

#[test]
fn probe_rejects_conflicting_modes_before_io() {
    for flag in ["--once", "--admission", "--personal", "--shared-drafts"] {
        let out = Command::new(worker_binary())
            .args([
                "--probe-host",
                flag,
                "--url",
                "http://127.0.0.1:1",
                "--worker-id",
                "fixture",
            ])
            .env("PROOFMESH_TOKEN", "fixture-token")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("fixture-token"));
    }
}

#[test]
fn admission_get_reports_framing_json_and_status_failures_without_replay() {
    use pm_worker::Error;
    use serde_json::json;
    let transport = json!({"ok":false,"error":Error::Transport.to_string()});
    let invalid = json!({"ok":false,"error":Error::InvalidReply.to_string()});
    let forbidden = json!({"ok":false,"http_status":403});
    for (response, expected) in [
        ("invalid status from temporary proxy\r\n", transport.clone()),
        ("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 51\r\n\r\n{\"member_id\":\"valid-prefix\"}", transport.clone()),
        ("HTTP/1.1 200 OK\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n10\r\n{", transport),
        ("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 1\r\n\r\n{", invalid),
        ("HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n", forbidden),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        thread::scope(|scope| {
            let client = scope.spawn(|| {
                Command::new(worker_binary())
                    .env_clear()
                    .env("PROOFMESH_TOKEN", "probe-token")
                    .args(["--probe-host", "--worker-id", "fixture", "--url", &base])
                    .output().unwrap()
            });
            let (path, _, conn) = read(&listener);
            assert_eq!(path, "/api/verifiers/heartbeat");
            reply(conn, 200, json!({"ok":true}));
            let (path, body, mut conn) = read(&listener);
            assert_eq!(path, "/api/verifiers/admission?worker_id=fixture&tier=basic");
            assert!(body.is_null());
            conn.write_all(response.as_bytes()).unwrap();
            drop(conn);
            let (path, _, conn) = read(&listener);
            assert_eq!(path, "/api/verifiers/jobs/claim");
            reply(conn, 200, json!({"job":null}));
            let output = client.join().unwrap();
            assert_eq!(output.status.code(), Some(1));
            assert!(output.stderr.is_empty());
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report["ok"], false);
            assert_eq!(report["steps"]["admission"], expected, "{response:?}");
            assert_eq!(report["steps"]["claim"]["ok"], true);
            assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        });
    }
}

#[test]
fn probe_accepts_release_smoke_flags_and_https_targets() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (path, _, s) = read(&listener);
        assert_eq!(path, "/api/verifiers/heartbeat");
        reply(s, 200, serde_json::json!({"ok":true}));
        let (path, _, s) = read(&listener);
        assert!(path.contains("/admission?worker_id=release-smoke-0123456789abcdef&tier=basic"));
        reply(
            s,
            200,
            serde_json::json!({"baseline_id":"fixture","session_seconds":60,"probes":{"L1":["Lean"]}}),
        );
        let (path, _, s) = read(&listener);
        assert_eq!(path, "/api/verifiers/jobs/claim");
        reply(s, 200, serde_json::json!({"job":null}));
    });
    let output = Command::new(worker_binary())
        .args([
            "--url",
            &format!("http://{addr}"),
            "--tier",
            "basic",
            "--sandbox-external",
            "--worker-id",
            "release-smoke-0123456789abcdef",
            "--probe-host",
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

    let heavy = Command::new(worker_binary())
        .args([
            "--url",
            "https://host.example",
            "--tier",
            "heavy",
            "--sandbox-external",
            "--worker-id",
            "release-smoke-0123456789abcdef",
            "--probe-host",
        ])
        .env("PROOFMESH_TOKEN", "synthetic-token")
        .output()
        .unwrap();
    assert_eq!(heavy.status.code(), Some(2));

    // HTTPS non-loopback URLs pass configuration validation (probe runs and reports transport failure).
    let https_dead = Command::new(worker_binary())
        .args([
            "--url",
            "https://127.0.0.1:1",
            "--tier",
            "basic",
            "--sandbox-external",
            "--worker-id",
            "release-smoke-0123456789abcdef",
            "--probe-host",
        ])
        .env("PROOFMESH_TOKEN", "synthetic-token")
        .output()
        .unwrap();
    assert_eq!(https_dead.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&https_dead.stdout).unwrap();
    assert_eq!(report["ok"], false);
    assert_eq!(report["probe"], "host_compatibility");
}

#[test]
fn healthcheck_checks_heartbeat_marker_freshness_and_flags() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("proofmesh-heartbeat");

    let missing = Command::new(worker_binary())
        .arg("--healthcheck")
        .env("PROOFMESH_HEARTBEAT_FILE", &marker)
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(1));

    std::fs::write(&marker, b"ok\n").unwrap();
    let fresh = Command::new(worker_binary())
        .args(["--healthcheck", "--max-age", "120"])
        .env("PROOFMESH_HEARTBEAT_FILE", &marker)
        .output()
        .unwrap();
    assert_eq!(fresh.status.code(), Some(0));

    for bad in [
        &["--healthcheck", "--max-age", "0"][..],
        &["--healthcheck", "--unknown"],
    ] {
        let out = Command::new(worker_binary())
            .args(bad)
            .env("PROOFMESH_HEARTBEAT_FILE", &marker)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn container_mode_accepts_compose_flags_and_rejects_conflicts() {
    use std::os::unix::fs::DirBuilderExt;
    for bad in [
        &["--sandbox-external", "--only-own", "--no-only-own"][..],
        &["--sandbox-external", "--tier", "heavy"],
        &["--sandbox-external", "--backend", "mock"],
        &["--sandbox-external", "--unknown"],
    ] {
        let out = Command::new(worker_binary())
            .env_clear()
            .args(bad)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{bad:?}");
    }

    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let state = tmp.path().join("state");
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(project.join(".lake/packages/mathlib/.lake/build/lib/lean")).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&state)
        .unwrap();
    std::fs::write(project.join("lean-toolchain"), "leanprover/lean4:v4.36.0\n").unwrap();
    let mathlib_rev = "11".repeat(20);
    std::fs::write(
        project.join("lake-manifest.json"),
        serde_json::json!({"packages": [{"name": "mathlib", "rev": mathlib_rev}]}).to_string(),
    )
    .unwrap();
    std::fs::write(
        project.join(".lake/packages/mathlib/.lake/build/lib/lean/Mathlib.olean"),
        b"stub",
    )
    .unwrap();
    std::fs::write(bin.join("lean"), b"").unwrap();
    std::fs::write(bin.join("lake"), b"").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let expected_rev = mathlib_rev.clone();
    let server = thread::spawn(move || {
        let (path, body, conn) = read_request(
            listener.accept().unwrap().0,
            Some("Bearer compose-fixture-token"),
        );
        assert_eq!(path, "/api/verifiers/heartbeat");
        assert_eq!(body["capabilities"]["only_own"], false);
        assert_eq!(body["capabilities"]["participant_shared_drafts"], true);
        assert_eq!(body["capabilities"]["mathlib_available"], true);
        assert_eq!(body["capabilities"]["mathlib_rev"], expected_rev);
        reply(conn, 403, serde_json::json!({"error": "denied"}));
    });
    let out = Command::new(worker_binary())
        .env_clear()
        .args(["--sandbox-external", "--no-only-own", "--once"])
        .env("PROOFMESH_URL", format!("http://{addr}"))
        .env("PROOFMESH_TOKEN", "compose-fixture-token")
        .env("PROOFMESH_CONTAINER_READINESS", "1")
        .env("PROOFMESH_LEAN_PROJECT", &project)
        .env("PROOFMESH_LEAN_BIN", &bin)
        .env("PROOFMESH_WORKER_STATE", &state)
        .output()
        .unwrap();
    server.join().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("HTTP 403"));
}
