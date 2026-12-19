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

fn report() -> Value {
    json!({"probe":"host_compatibility","ok":true,"steps":{
        "heartbeat":{"ok":true}, "admission":{"ok":true}, "claim":{"ok":true,"claimed_job":true,"job_id":"private-job"}}})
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
printf '%s\n' "$@" > "$FIXTURE/args"
printf '%s\n' "$6" > "$FIXTURE/env-path"
[ "$1" = run ] && [ "$2" = --rm ] && [ "$3" = --name ] && [ "$5" = --env-file ]
IFS= read -r entry < "$6"
[ "$entry" = 'PROOFMESH_TOKEN=synthetic-probe-token' ]
[ -z "${SYNTHETIC_TOKEN+x}" ]
ls -ld "$6" | cut -c 1-10 > "$FIXTURE/mode"
printf 'private-probe-stderr\n' >&2
if [ -f "$FIXTURE/delay" ]; then exec sleep 8; fi
cat "$FIXTURE/report"
exit "${PROBE_EXIT:-0}"
"#,
    )
    .unwrap();
    fs::set_permissions(docker, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(dir.join("report"), report().to_string()).unwrap();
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
    status: &str,
    body: &str,
    location: Option<&str>,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/root", listener.local_addr().unwrap());
    let location = location
        .map(|s| format!("Location: {s}\r\n"))
        .unwrap_or_default();
    let data = format!("HTTP/1.1 {status}\r\n{location}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut lines = BufReader::new(&stream).lines().map(|l| l.unwrap());
        assert_eq!(lines.next().unwrap(), "GET /root/api/health HTTP/1.1");
        let headers: Vec<_> = lines.take_while(|line| !line.is_empty()).collect();
        assert!(headers
            .iter()
            .any(|h| h.eq_ignore_ascii_case(&format!("Authorization: Bearer {TOKEN}"))));
        stream.write_all(data.as_bytes()).unwrap();
    });
    (url, handle)
}

fn output(cmd: &mut Command, status: &str, body: &str, redirect: Option<&str>) -> Output {
    let (url, server) = health_server(status, body, redirect);
    let out = cmd.args(["--url", &url]).output().unwrap();
    server.join().unwrap();
    for private in [TOKEN, "private-probe-stderr", "private-job", "private-body"] {
        assert!(!String::from_utf8_lossy(&out.stdout).contains(private));
        assert!(!String::from_utf8_lossy(&out.stderr).contains(private));
    }
    out
}
const HEALTH: &str = r#"{"component":"pm-host","version":"fixture"}"#;

#[test]
fn runs_the_pinned_digest_once_with_private_env_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    setup(dir);
    let credential = dir.join("token");
    fs::write(&credential, format!("{TOKEN}\n")).unwrap();
    let out = output(
        command(dir)
            .args(["--token-file", credential.to_str().unwrap()])
            .env("SYNTHETIC_TOKEN", "wrong-token"),
        "200 OK",
        HEALTH,
        None,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("smoke PASS"));
    assert!(String::from_utf8_lossy(&out.stdout).contains("reclaim the probe lease"));
    let args = fs::read_to_string(dir.join("args")).unwrap();
    let argv: Vec<_> = args.lines().collect();
    assert_eq!(argv[2], "--name");
    assert_eq!(argv[3], argv[13]);
    assert_eq!(argv[6], format!("{IMAGE}@{DIGEST}"));
    assert_eq!(
        &argv[9..13],
        &["--tier", "basic", "--sandbox-external", "--worker-id"]
    );
    let suffix = argv[13].strip_prefix("release-smoke-").unwrap();
    assert_eq!(suffix.len(), 24);
    assert!(suffix.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(&argv[14..], &["--probe-host"]);
    assert!(!args.contains(TOKEN));
    assert_eq!(
        fs::read_to_string(dir.join("mode")).unwrap().trim(),
        "-rw-------"
    );
    assert!(!Path::new(argv[5]).exists());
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
        ("200 OK", r#"{"component":"other","version":"v"}"#, None),
        ("200 OK", r#"{"component":"pm-host","version":" "}"#, None),
        ("200 OK", "private-body", None),
    ] {
        let out = output(&mut command(dir), status, body, redirect);
        assert_eq!(out.status.code(), Some(1));
        assert!(!dir.join("args").exists());
    }
    assert_eq!(
        sink.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn rejects_failed_step_invalid_json_nonzero_exit_and_timeout() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    setup(dir);
    let mut denied = report();
    denied["steps"]["claim"] = json!({"ok":false,"http_status":403,"body":"private-body"});
    let mut contradictory = report();
    contradictory["steps"]["heartbeat"]["http_status"] = json!(401);
    for (body, code, diagnostic) in [
        (contradictory.to_string(), "0", "heartbeat: HTTP 401"),
        ("x".repeat(1024 * 1024 + 1), "0", "size limit"),
        (denied.to_string(), "1", "claim: HTTP 403"),
        ("private-body".into(), "0", "no JSON"),
        (
            report().to_string(),
            "9",
            "non-zero despite an ok-looking report",
        ),
    ] {
        fs::write(dir.join("report"), body).unwrap();
        let out = output(command(dir).env("PROBE_EXIT", code), "200 OK", HEALTH, None);
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains(diagnostic));
        assert!(!Path::new(fs::read_to_string(dir.join("env-path")).unwrap().trim()).exists());
    }
    fs::write(dir.join("delay"), "").unwrap();
    let out = output(
        command(dir).args(["--timeout", "1"]),
        "200 OK",
        HEALTH,
        None,
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("timed out"));
    assert!(!Path::new(fs::read_to_string(dir.join("env-path")).unwrap().trim()).exists());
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
    assert!(!dir.join("args").exists());
}
