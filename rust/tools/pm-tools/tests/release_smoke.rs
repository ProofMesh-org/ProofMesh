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
printf '%s\n' "$@" > "$FIXTURE/args"
printf '%s\n' "$4" > "$FIXTURE/env-path"
[ "$1" = run ] && [ "$2" = --rm ] && [ "$3" = --env-file ]
IFS= read -r entry < "$4"
[ "$entry" = 'PROOFMESH_TOKEN=synthetic-probe-token' ]
[ -z "${SYNTHETIC_TOKEN+x}" ]
ls -ld "$4" | cut -c 1-10 > "$FIXTURE/mode"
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
    assert_eq!(argv[4], format!("{IMAGE}@{DIGEST}"));
    assert_eq!(
        &argv[7..11],
        &["--tier", "basic", "--sandbox-external", "--worker-id"]
    );
    let suffix = argv[11].strip_prefix("release-smoke-").unwrap();
    assert_eq!(suffix.len(), 24);
    assert!(suffix.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(&argv[12..], &["--probe-host"]);
    assert!(!args.contains(TOKEN));
    assert_eq!(
        fs::read_to_string(dir.join("mode")).unwrap().trim(),
        "-rw-------"
    );
    assert!(!Path::new(argv[3]).exists());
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
}

/// Reproduce the legacy comparison with `--ignored --nocapture`. The actual Worker
/// supplies the probe report; only the container launcher and remote Host are synthetic.
#[test]
#[ignore = "compares the legacy Python entry point and uses its mock Worker"]
fn compare_legacy_driver_and_real_worker_over_loopback() {
    use std::io::Read;
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let shim = dir.join("docker");
    fs::write(
        &shim,
        r#"#!/bin/sh
set -eu
test "$1" = run && test "$2" = --rm && test "$3" = --env-file
IFS= read -r entry < "$4"
export PROOFMESH_TOKEN="${entry#PROOFMESH_TOKEN=}"
test "$5" = "$REFERENCE"
shift 5
exec python3 -B -m proofmesh.worker --dev-mock --no-auto-discover --selfcheck-interval 0 "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o700)).unwrap();
    for scenario in ["healthy", "denied", "redirect"] {
        let mut baseline = None;
        for legacy in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            listener.set_nonblocking(true).unwrap();
            let mut cmd = if legacy {
                let mut cmd = Command::new("python3");
                cmd.arg(root.join("scripts/release_smoke.py"));
                cmd
            } else {
                Command::new(env!("CARGO_BIN_EXE_release-smoke"))
            };
            let path = std::env::join_paths(
                std::iter::once(dir.to_owned())
                    .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
            )
            .unwrap();
            cmd.env_clear()
                .current_dir(dir)
                .env("PATH", path)
                .env("HOME", dir)
                .env("TMPDIR", dir)
                .env("REFERENCE", format!("{IMAGE}@{DIGEST}"))
                .env("PYTHONPATH", &root)
                .env("PROOFMESH_TOKEN", TOKEN)
                .args([
                    "--image",
                    IMAGE,
                    "--digest",
                    DIGEST,
                    "--url",
                    &url,
                    "--timeout",
                    "10",
                ]);
            let server = thread::spawn(move || {
                let mut requests = Vec::new();
                let deadline = std::time::Instant::now() + Duration::from_secs(15);
                while requests.len() < (if scenario == "redirect" { 1 } else { 4 }) {
                    let (mut conn, _) = match listener.accept() {
                        Ok(pair) => pair,
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                && std::time::Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(10));
                            continue;
                        }
                        Err(e) => panic!("fixture did not receive the expected requests: {e}"),
                    };
                    conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                    let mut input = BufReader::new(&conn);
                    let mut line = String::new();
                    input.read_line(&mut line).unwrap();
                    let mut parts = line.split_whitespace();
                    let method = parts.next().unwrap().to_owned();
                    let path = parts.next().unwrap().split('?').next().unwrap().to_owned();
                    let mut size = 0;
                    let mut authorized = false;
                    for header in (&mut input)
                        .lines()
                        .map(Result::unwrap)
                        .take_while(|h| !h.is_empty())
                    {
                        let (name, value) = header.split_once(':').unwrap();
                        if name.eq_ignore_ascii_case("Content-Length") {
                            size = value.trim().parse().unwrap();
                        }
                        if name.eq_ignore_ascii_case("Authorization") {
                            authorized = value.trim() == format!("Bearer {TOKEN}");
                        }
                    }
                    assert!(authorized);
                    let mut body = vec![0; size];
                    input.read_exact(&mut body).unwrap();
                    let (status, payload) = match (method.as_str(), path.as_str()) {
                        ("GET", "/api/health") if scenario == "redirect" => (307, json!({})),
                        ("GET", "/api/health") => {
                            (200, json!({"component":"pm-host","version":"fixture"}))
                        }
                        ("POST", "/api/verifiers/heartbeat") => (200, json!({"ok":true})),
                        ("GET", "/api/verifiers/admission") => {
                            (200, json!({"baseline_id":"synthetic"}))
                        }
                        ("POST", "/api/verifiers/jobs/claim") => {
                            let claim: Value = serde_json::from_slice(&body).unwrap();
                            assert_eq!(claim["only_own"], true);
                            assert_eq!(claim["wait_seconds"], 0);
                            if scenario == "denied" {
                                (403, json!({"error":"private-body"}))
                            } else {
                                (200, json!({"job":null}))
                            }
                        }
                        _ => panic!("unexpected fixture route"),
                    };
                    let payload = payload.to_string();
                    let redirect = if status == 307 {
                        "Location: /forbidden-target\r\n"
                    } else {
                        ""
                    };
                    write!(conn,"HTTP/1.1 {status} Fixture\r\n{redirect}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",payload.len()).unwrap();
                    requests.push((method, path));
                }
                requests
            });
            let out = cmd.output().unwrap();
            let requests = server.join().unwrap();
            assert_eq!(
                out.status.code(),
                Some(if scenario == "healthy" { 0 } else { 1 })
            );
            let diagnostic = String::from_utf8_lossy(&out.stderr);
            assert!(!diagnostic.contains(TOKEN) && !diagnostic.contains("private-body"));
            if scenario == "denied" {
                assert!(diagnostic.contains("claim: HTTP 403"));
            }
            let paths: Vec<_> = requests.iter().map(|r| r.1.as_str()).collect();
            if scenario == "redirect" {
                assert_eq!(paths, ["/api/health"]);
            } else {
                assert_eq!(
                    paths,
                    [
                        "/api/health",
                        "/api/verifiers/heartbeat",
                        "/api/verifiers/admission",
                        "/api/verifiers/jobs/claim"
                    ]
                );
            }
            let observed = (out.stdout, requests);
            if let Some(expected) = baseline.as_ref() {
                assert_eq!(expected, &observed);
            } else {
                baseline = Some(observed);
            }
        }
    }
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
