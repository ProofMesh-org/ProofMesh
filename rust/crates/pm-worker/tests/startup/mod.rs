//! Personal node startup through the real binary, stopping before any Lean
//! challenge. This exercises heartbeat transport, not team admission policy.
use super::{read_request, worker_binary};
use serde_json::json;
use std::{
    fs,
    io::{ErrorKind, Write},
    net::TcpListener,
    os::unix::fs::{symlink, DirBuilderExt, PermissionsExt},
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

// A failed assertion must also stop a retrying daemon.
struct Daemon(std::process::Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Node {
    root: tempfile::TempDir,
    token: PathBuf,
    listener: TcpListener,
}

impl Node {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(dir.join("state"))
            .unwrap();
        fs::create_dir(dir.join("project")).unwrap();
        fs::write(dir.join("project/.proofmesh-revision"), "a".repeat(40)).unwrap();
        let token = dir.join("token with spaces");
        fs::write(&token, "fixture-canary\r\n").unwrap();
        fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        Self {
            root,
            token,
            listener,
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.listener.local_addr().unwrap())
    }

    fn command(&self) -> Command {
        let dir = self.root.path();
        let mut cmd = Command::new(worker_binary());
        cmd.env_clear()
            .env("PROOFMESH_WORKER_MODE", "isolated-personal")
            .env("PROOFMESH_URL", self.url())
            .env("PROOFMESH_WORKER_ID", "fixture")
            .env("PROOFMESH_WORKER_STATE", dir.join("state"))
            .env("PROOFMESH_TOKEN_FILE", &self.token)
            .env("PROOFMESH_LEAN_PROJECT", dir.join("project"))
            .env("PROOFMESH_LEAN_BIN", dir)
            .env("PROOFMESH_LEAN_TOOLCHAIN", "leanprover/lean4:v4.36.0")
            .env("PROOFMESH_LAKE_MANIFEST_SHA256", "b".repeat(64))
            .env("PROOFMESH_PROJECT_REVISION", "a".repeat(40));
        cmd
    }

    fn run(&self, cmd: &mut Command, responses: &[&str], expected: pm_worker::Error) {
        let mut child = Daemon(
            cmd.stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut attempts = 0;
        let mut instance = None;
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                panic!("startup timeout after {attempts} requests");
            }
            let conn = match self.listener.accept() {
                Ok((conn, _)) => conn,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let (path, body, mut conn) = read_request(conn, Some("Bearer fixture-canary"));
            assert_eq!(path, "/api/verifiers/heartbeat");
            assert_eq!(body["worker_id"], "fixture");
            assert_eq!(body["backend"], "lean");
            let caps = &body["capabilities"];
            assert_eq!(caps["only_own"], true);
            assert_eq!(caps["image_tier"], "basic");
            assert_eq!(caps["classes"], json!(["SHORT"]));
            assert_eq!(caps["kinds"], json!(["L1"]));
            let id = caps["selfcheck_instance"].as_str().unwrap();
            assert_eq!(instance.get_or_insert_with(|| id.to_owned()), id);
            conn.write_all(responses[attempts].as_bytes()).unwrap();
            attempts += 1;
        };
        assert_eq!(status.code(), Some(1));
        assert!(std::io::read_to_string(child.0.stdout.take().unwrap())
            .unwrap()
            .is_empty());
        assert_eq!(
            std::io::read_to_string(child.0.stderr.take().unwrap())
                .unwrap()
                .trim(),
            expected.to_string()
        );
        assert_eq!(attempts, responses.len());
        assert_eq!(
            self.listener.accept().unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
    }
}

const DENIED: &str = "HTTP/1.1 403 Forbidden\r\nContent-Length: 6\r\n\r\ncanary";

#[test]
fn personal_token_file_and_url_validation() {
    let node = Node::new();
    let reject = |cmd: &mut Command| node.run(cmd, &[], pm_worker::Error::Configuration);
    for url in [
        format!("ftp://{}", node.listener.local_addr().unwrap()),
        format!(
            "http://user:fixture-canary@{}",
            node.listener.local_addr().unwrap()
        ),
        format!("{}?token=fixture-canary", node.url()),
        format!("{}#fixture-canary", node.url()),
    ] {
        reject(node.command().args(["--personal", "--url", &url]));
    }
    let alias = node.root.path().join("alias");
    symlink(&node.token, &alias).unwrap();
    reject(
        node.command()
            .args(["--personal", "--token-file"])
            .arg(alias),
    );
    fs::set_permissions(&node.token, fs::Permissions::from_mode(0o644)).unwrap();
    reject(node.command().arg("--personal"));
    fs::set_permissions(&node.token, fs::Permissions::from_mode(0o600)).unwrap();
    for invalid in [
        "\n".to_owned(),
        "fixture-canary\nsecond".into(),
        "x".repeat(4097),
    ] {
        fs::write(&node.token, invalid).unwrap();
        reject(node.command().arg("--personal"));
    }
    fs::write(&node.token, "fixture-canary\n").unwrap();
    let out = node
        .command()
        .args(["--personal", "--token", "fixture-canary", "--token-file"])
        .arg(&node.token)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("fixture-canary"));
    node.run(
        node.command().arg("--personal"),
        &[DENIED],
        pm_worker::Error::Status(403),
    );
}

#[test]
fn personal_heartbeat_distinguishes_transport_from_invalid_json() {
    let node = Node::new();
    for first in [
        "invalid status from temporary proxy\r\n",
        "HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nContent-Length: 25\r\n\r\n{}",
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n",
    ] {
        node.run(
            node.command().arg("--personal"),
            &[first, DENIED],
            pm_worker::Error::Status(403),
        );
        node.run(
            node.command().args(["--personal", "--once"]),
            &[first],
            pm_worker::Error::Transport,
        );
    }
    node.run(
        node.command().arg("--personal"),
        &["HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n{"],
        pm_worker::Error::InvalidReply,
    );
}

#[test]
fn personal_bundle_argv_replays_with_explicit_host_and_token_file() {
    let node = Node::new();
    let out = node.command().arg("--bundle-info").output().unwrap();
    assert!(out.status.success());
    assert!(out.stderr.is_empty());
    assert!(!String::from_utf8_lossy(&out.stdout).contains("fixture-canary"));
    let bundle: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let argv = bundle["argv"].as_array().unwrap();
    assert_eq!(argv[0], "{artifact}");
    assert_eq!(
        bundle["runtime"],
        json!({"backend":"lean","tier":"basic","only_own":true,"kinds":["L1"],"classes":["SHORT"]})
    );
    let mut cmd = node.command();
    cmd.env("PROOFMESH_URL", "invalid")
        .env("PROOFMESH_TOKEN_FILE", node.root.path().join("missing"))
        .env("PROOFMESH_WORKER_ID", "other");
    for arg in &argv[1..] {
        match arg.as_str().unwrap() {
            "{host}" => cmd.arg(node.url()),
            "{token_file}" => cmd.arg(&node.token),
            literal => cmd.arg(literal),
        };
    }
    cmd.args(["--worker-id", "fixture", "--once"]);
    node.run(&mut cmd, &[DENIED], pm_worker::Error::Status(403));
}
