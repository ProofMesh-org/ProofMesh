//! Local HTTP and process-boundary checks. The executable named `docker` is a fixture.
#![cfg(unix)]
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
    thread,
    time::Duration,
};

const TOKEN: &str = "synthetic-probe-token";
const IMAGE: &str = "fixture.test/team/worker";
const DIGEST: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const WORKER_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn bundle_info() -> Value {
    json!({
        "schema": 2,
        "artifact": "pm-worker",
        "worker_version": "0.1.0",
        "files": {
            "pm-worker": {
                "sha256": WORKER_SHA,
                "size": 4096
            }
        }
    })
}

fn setup(dir: &Path) {
    let docker = dir.join("docker");
    fs::write(
        &docker,
        r#"#!/bin/sh
set -eu
if [ "$1" = rm ] && [ "$2" = -f ]; then
  printf '%s\n' "$3" >> "$FIXTURE/removed"
  exit 0
fi
printf '%s\n' "$*" >> "$FIXTURE/calls"
[ -z "${SYNTHETIC_TOKEN+x}" ]
[ -z "${PROOFMESH_TOKEN+x}" ]
printf 'private-probe-stderr\n' >&2
if [ -f "$FIXTURE/delay" ]; then exec sleep 8; fi
last=""
for arg in "$@"; do last="$arg"; done
case "$last" in
  --version)
    cat "$FIXTURE/version"
    exit "${VER_EXIT:-0}"
    ;;
  --bundle-info)
    cat "$FIXTURE/bundle-info"
    exit "${INFO_EXIT:-0}"
    ;;
  --healthcheck)
    exit "${HC_EXIT:-1}"
    ;;
  *)
    exit 99
    ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(docker, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(dir.join("version"), "0.1.0\n").unwrap();
    fs::write(dir.join("bundle-info"), bundle_info().to_string()).unwrap();
}

fn command(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_release-smoke"));
    cmd.env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
        .env("FIXTURE", dir)
        .env("TMPDIR", dir)
        .env("SYNTHETIC_TOKEN", TOKEN)
        .args([
            "--image",
            IMAGE,
            "--digest",
            DIGEST,
            "--token-env",
            "SYNTHETIC_TOKEN",
        ]);
    cmd
}

fn health_server(
    expected_path: &'static str,
    require_auth: bool,
    status: &str,
    body: &str,
    location: Option<&str>,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/root", listener.local_addr().unwrap());
    let location = location
        .map(|s| format!("Location: {s}\r\n"))
        .unwrap_or_default();
    let data = format!(
        "HTTP/1.1 {status}\r\n{location}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut lines = BufReader::new(&stream).lines().map(|l| l.unwrap());
        assert_eq!(
            lines.next().unwrap(),
            format!("GET {expected_path} HTTP/1.1")
        );
        let headers: Vec<_> = lines.take_while(|line| !line.is_empty()).collect();
        if require_auth {
            assert!(headers
                .iter()
                .any(|h| h.eq_ignore_ascii_case(&format!("Authorization: Bearer {TOKEN}"))));
        }
        stream.write_all(data.as_bytes()).unwrap();
    });
    (url, handle)
}

fn output(cmd: &mut Command, status: &str, body: &str, redirect: Option<&str>) -> Output {
    let (url, server) = health_server("/root/api/health", true, status, body, redirect);
    let out = cmd.args(["--url", &url]).output().unwrap();
    server.join().unwrap();
    for private in [TOKEN, "private-probe-stderr", "private-body"] {
        assert!(!String::from_utf8_lossy(&out.stdout).contains(private));
        assert!(!String::from_utf8_lossy(&out.stderr).contains(private));
    }
    out
}

const HEALTH: &str = r#"{"ok":true,"version":"fixture","api_mode":"headless","database_backend":"postgresql","backend":"lean","verifier_mode":"remote","roles":["draft_verifier"],"role":"draft_verifier","member_id":"smoke","l1_sandbox":"remote","unsafe_host_l1":false,"metacognition":false}"#;

#[test]
fn runs_the_pinned_digest_offline_probes_and_optional_verifier_healthz() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    setup(dir);
    let credential = dir.join("token");
    fs::write(&credential, format!("{TOKEN}\n")).unwrap();
    let (verifier_url, verifier_server) =
        health_server("/root/healthz", false, "200 OK", r#"{"ok":true}"#, None);
    let out = output(
        command(dir)
            .args([
                "--token-file",
                credential.to_str().unwrap(),
                "--verifier-url",
                &verifier_url,
            ])
            .env("SYNTHETIC_TOKEN", "wrong-token"),
        "200 OK",
        HEALTH,
        None,
    );
    verifier_server.join().unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("independent verifier /healthz check passed"));
    assert!(stdout.contains("smoke PASS: pm-worker 0.1.0"));
    let calls = fs::read_to_string(dir.join("calls")).unwrap();
    let lines: Vec<_> = calls.lines().collect();
    assert_eq!(lines.len(), 3, "{calls}");
    let pinned = format!("{IMAGE}@{DIGEST}");
    for (line, flag) in lines
        .iter()
        .zip(["--version", "--bundle-info", "--healthcheck"])
    {
        assert!(line.contains("--network=none"), "{line}");
        assert!(line.contains("--cap-drop=ALL"), "{line}");
        assert!(
            line.contains("--security-opt=no-new-privileges:true"),
            "{line}"
        );
        assert!(line.contains(&pinned), "{line}");
        assert!(line.ends_with(flag), "{line}");
        assert!(!line.contains(TOKEN), "{line}");
        assert!(!line.contains("--probe-host"), "{line}");
        assert!(!line.contains("--sandbox-external"), "{line}");
    }
}

#[test]
fn refuses_redirect_and_invalid_target_before_launching_the_probe() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    setup(dir);
    let sink = TcpListener::bind("127.0.0.1:0").unwrap();
    sink.set_nonblocking(true).unwrap();
    let location = format!("http://{}/private", sink.local_addr().unwrap());
    for (status, body, redirect) in [
        ("302 Found", "private-body", Some(location.as_str())),
        ("401 Unauthorized", "private-body", None),
        (
            "200 OK",
            r#"{"ok":false,"version":"v","api_mode":"headless","database_backend":"postgresql"}"#,
            None,
        ),
        (
            "200 OK",
            r#"{"ok":true,"version":" ","api_mode":"headless","database_backend":"postgresql"}"#,
            None,
        ),
        ("200 OK", r#"{"ok":true,"version":"v"}"#, None),
        ("200 OK", r#"{"component":"pm-host","version":"v"}"#, None),
        ("200 OK", "private-body", None),
    ] {
        let out = output(&mut command(dir), status, body, redirect);
        assert_eq!(out.status.code(), Some(1));
        assert!(!dir.join("calls").exists());
    }
    assert_eq!(
        sink.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );

    let (verifier_url, verifier_server) =
        health_server("/root/healthz", false, "200 OK", r#"{"ok":false}"#, None);
    let out = output(
        command(dir).args(["--verifier-url", &verifier_url]),
        "200 OK",
        HEALTH,
        None,
    );
    verifier_server.join().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(!dir.join("calls").exists());
}

#[test]
fn rejects_bad_bundle_info_healthcheck_regression_and_timeout() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    setup(dir);

    let mut mismatched = bundle_info();
    mismatched["worker_version"] = json!("9.9.9");
    let info = bundle_info().to_string();
    for (body, info_exit, hc_exit, diagnostic) in [
        (mismatched.to_string(), "0", "1", "does not match"),
        ("x".repeat(1024 * 1024 + 1), "0", "1", "size limit"),
        ("private-body".into(), "0", "1", "no valid JSON"),
        (info.clone(), "2", "1", "--bundle-info probe"),
        (info.clone(), "0", "0", "expected exit 1"),
        (info, "0", "2", "expected exit 1"),
    ] {
        fs::write(dir.join("bundle-info"), body).unwrap();
        let out = output(
            command(dir)
                .env("INFO_EXIT", info_exit)
                .env("HC_EXIT", hc_exit),
            "200 OK",
            HEALTH,
            None,
        );
        assert_eq!(out.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(diagnostic),
            "expected {diagnostic:?} in {:?}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fs::write(dir.join("bundle-info"), bundle_info().to_string()).unwrap();
    fs::write(dir.join("delay"), "").unwrap();
    let out = output(
        command(dir).args(["--timeout", "1"]),
        "200 OK",
        HEALTH,
        None,
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("timed out"));
    let removed = fs::read_to_string(dir.join("removed")).unwrap();
    assert!(
        removed
            .lines()
            .any(|line| line.starts_with("release-smoke-")),
        "expected docker rm -f cleanup on timeout, got: {removed:?}"
    );
}

#[test]
fn rejects_invalid_inputs_before_health_or_docker() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    setup(dir);
    for (name, value) in [
        ("--digest", "sha256:ABC"),
        ("--image", "REGISTRY/worker"),
        ("--url", "http://fixture.invalid"),
        ("--url", "https://synthetic-probe-token@fixture.invalid"),
        ("--verifier-url", "http://fixture.invalid"),
    ] {
        let out = command(dir)
            .args(["--url", "http://127.0.0.1:0", name, value])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(!String::from_utf8_lossy(&out.stderr).contains(TOKEN));
    }
    for token in ["", "line1\nline2", "token with spaces"] {
        let out = command(dir)
            .env("SYNTHETIC_TOKEN", token)
            .args(["--url", "http://127.0.0.1:0"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains("invalid or empty token"));
    }
    assert!(!dir.join("calls").exists());
}
