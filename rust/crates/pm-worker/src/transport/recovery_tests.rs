use super::*;
use pm_domain::ClaimedVerificationJob;
use serde_json::json;
use std::{
    env, fs,
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Command, Stdio},
    sync::{atomic::AtomicBool, Barrier},
    thread,
};

const WORKER: &str = "fixture-worker";
const JOB: &str = "fixture-job";
const SECRET: &str = "synthetic-credential-do-not-persist";
const PROOF: &str = "synthetic-proof-do-not-persist";
fn open(base: &str, path: &Path) -> Host {
    Host::new(base, SECRET, Duration::from_secs(10))
        .unwrap()
        .with_completion_journal(path)
        .unwrap()
}
fn report() -> Value {
    json!({"ok":false,"guard_ok":true,"compiler_checked":true,"backend":"lean","diagnostic":PROOF})
}
fn registration() -> Registration {
    let mut reg = Registration::new(WORKER.into()).unwrap();
    reg.sample_capacity(Instant::now(), || pm_executor::capacity::MemorySample {
        available_bytes: Some(8 << 30),
        ..Default::default()
    });
    reg.ready = true;
    reg
}
fn claim(epoch: i32) -> Value {
    let mut v = json!({"job":ClaimedVerificationJob{job_id:JOB.into(),worker_id:WORKER.into(),kind:"L1".into(),job_class:"SHORT".into(),backend:"lean".into(),trust_tier:"DRAFT".into(),lease_epoch:epoch,lease_expires_at:500.0,source:PROOF.into(),..Default::default()}});
    v["job"]["lease_ttl"] = json!(30);
    v
}
fn lease(epoch: i32) -> Lease {
    let now = Instant::now();
    registration()
        .accept_claim(&claim(epoch), now, now)
        .unwrap()
        .unwrap()
}
fn read_request(listener: &TcpListener) -> (String, Value, TcpStream) {
    let start = Instant::now();
    let stream = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "missing Worker POST"
                );
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("{e}"),
        }
    };
    read_post(stream)
}

fn read_post(stream: TcpStream) -> (String, Value, TcpStream) {
    // Windows Winsock accept() inherits nonblocking mode from the listener.
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.starts_with("POST "));
    let path = line.split_whitespace().nth(1).unwrap().to_owned();
    let mut n = 0;
    loop {
        line.clear();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                n = value.trim().parse().unwrap();
            }
        }
    }
    let mut body = vec![0; n];
    reader.read_exact(&mut body).unwrap();
    (
        path,
        serde_json::from_slice(&body).unwrap(),
        reader.into_inner(),
    )
}
fn reply(mut conn: TcpStream, body: Value) {
    let bytes = body.to_string();
    write!(conn,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",bytes.len(),bytes).unwrap();
}

#[test]
fn pooled_claim_disconnect_and_timeout_do_not_replay() {
    // A proxy can terminate keep-alive or synthesize a 502. Isolate loopback
    // traffic without mutating the environment of parallel tests.
    if env::var_os("PM_DIRECT_CLAIM_TEST").is_none() {
        let output = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "transport::recovery_tests::pooled_claim_disconnect_and_timeout_do_not_replay",
            ])
            .env("PM_DIRECT_CLAIM_TEST", "1")
            .env("NO_PROXY", "127.0.0.1")
            .env("no_proxy", "127.0.0.1")
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && log.contains("1 passed"),
            "{log} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    check_pooled_claim(true, Duration::from_secs(5));
    check_pooled_claim(false, Duration::from_secs(1));
}

fn check_pooled_claim(disconnect: bool, timeout: Duration) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let host = Host::new(&base, SECRET, timeout).unwrap();
    let body = json!({"worker_id":"fixture"});
    thread::scope(|scope| {
        let client = scope.spawn(|| {
            assert_eq!(host.post(&["heartbeat"], &body), Ok(json!({})));
            host.post(&["jobs", "claim"], &body)
        });
        let (path, _, mut conn) = read_request(&listener);
        assert_eq!(path, "/api/verifiers/heartbeat");
        conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\n{}")
            .unwrap();
        // Read the whole POST on the original socket before losing the response.
        let (path, sent, mut conn) = read_post(conn);
        assert_eq!(path, "/api/verifiers/jobs/claim");
        assert_eq!(sent, body);
        if disconnect {
            conn.shutdown(std::net::Shutdown::Write).unwrap();
        }
        // Otherwise leave both halves open until the configured request timeout.
        assert_eq!(
            conn.read(&mut [0]).unwrap(),
            0,
            "client must close the pooled socket"
        );
        assert_eq!(client.join().unwrap(), Err(Error::Transport));
    });
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn truncated_success_response_does_not_replay_claim() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let host = Host::new(&base, SECRET, Duration::from_secs(5)).unwrap();
    let body = json!({"worker_id": WORKER});
    thread::scope(|s| {
        let client = s.spawn(|| host.post(&["jobs", "claim"], &body));
        let (path, sent, mut conn) = read_request(&listener);
        assert_eq!(path, "/api/verifiers/jobs/claim");
        assert_eq!(sent, body);
        // The Host consumed the whole claim. Only the start of a 200 reply arrives.
        conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\nConnection: close\r\n\r\n{")
            .unwrap();
        drop(conn);
        assert_eq!(client.join().unwrap(), Err(Error::Transport));
    });
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn crash_after_delivery_blocks_resend_and_execution() {
    if let (Ok(base), Some(path)) = (
        env::var("PM_WORKER_CRASH_BASE"),
        env::var_os("PM_WORKER_CRASH_DB"),
    ) {
        open(&base, Path::new(&path))
            .complete(&mut lease(3), report())
            .unwrap();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.sqlite");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut child = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "transport::recovery_tests::crash_after_delivery_blocks_resend_and_execution",
        ])
        .env("PM_WORKER_CRASH_BASE", &base)
        .env("PM_WORKER_CRASH_DB", &path)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let (route, body, stream) = read_request(&listener);
    assert_eq!(route, "/api/verifiers/jobs/fixture-job/complete");
    assert_eq!(body["result"], report());
    child.kill().unwrap();
    child.wait().unwrap();
    drop(stream);
    let host = open(&base, &path);
    let pending = host.pending_completions(WORKER).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].epoch, 3);
    assert_eq!(
        host.completion_state(WORKER, JOB, 3).unwrap(),
        Some(State::Unconfirmed)
    );
    assert_eq!(
        host.complete(&mut lease(3), report()),
        Err(Error::Unconfirmed)
    );
    let mut changed = report();
    changed["duration_ms"] = json!(17);
    assert_eq!(
        host.complete(&mut lease(3), changed),
        Err(Error::CompletionConflict)
    );
    assert_eq!(host.completion_state(WORKER, JOB, 4).unwrap(), None);
    assert_eq!(host.renew(&mut lease(3)), Err(Error::NotReady));
    let mut reg = registration();
    let scoped = thread::scope(|s| {
        let claiming = s.spawn(|| host.claim_personal(&mut reg));
        let (route, _, conn) = read_request(&listener);
        assert!(route.ends_with("/jobs/claim"));
        reply(conn, claim(3));
        claiming.join().unwrap().unwrap().unwrap()
    });
    let mut replayed = scoped;
    assert_eq!(replayed.state(Instant::now()), State::Unconfirmed);
    assert_eq!(
        host.supervise(&mut replayed, &AtomicBool::new(false), |_| panic!(
            "re-executed"
        )),
        Err(Error::NotReady)
    );
    assert!(listener.accept().is_err());
    drop(host);
    for file in fs::read_dir(dir.path()).unwrap() {
        let bytes = fs::read(file.unwrap().path()).unwrap();
        for value in [SECRET, PROOF, JOB, WORKER] {
            assert!(!bytes.windows(value.len()).any(|s| s == value.as_bytes()));
        }
    }
}

#[test]
fn concurrent_completions_only_send_once_and_confirm_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.sqlite");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let barrier = Barrier::new(2);
    thread::scope(|s| {
        let jobs: Vec<_> = (0..2)
            .map(|_| {
                s.spawn(|| {
                    let host = open(&base, &path);
                    barrier.wait();
                    host.complete(&mut lease(3), report())
                })
            })
            .collect();
        let (_, _, stream) = read_request(&listener);
        reply(stream, json!({"ok":true}));
        for job in jobs {
            assert!(matches!(
                job.join().unwrap(),
                Ok(()) | Err(Error::Unconfirmed)
            ));
        }
    });
    let host = open(&base, &path);
    let mut l = lease(3);
    host.complete(&mut l, report()).unwrap();
    assert_eq!(l.state(Instant::now()), State::Confirmed);
    assert!(host.pending_completions(WORKER).unwrap().is_empty());
    assert!(host
        .completion_state("another-worker", JOB, 3)
        .unwrap()
        .is_none());
    assert!(open(&format!("{base}/another"), &path)
        .completion_state(WORKER, JOB, 3)
        .unwrap()
        .is_none());
    assert!(listener.accept().is_err());
}

#[test]
fn confirmation_write_failure_preserves_the_pre_send_fence() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.sqlite");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let host = open(&base, &path);
    let mut l = lease(3);
    thread::scope(|s| {
        let sender = s.spawn(|| host.complete(&mut l, report()));
        let (_, _, socket) = read_request(&listener);
        let database = rusqlite::Connection::open(&path).unwrap();
        database.execute_batch("CREATE TRIGGER fail_ack BEFORE UPDATE ON worker_completions_v1 BEGIN SELECT RAISE(ABORT,'fixture write failure'); END;").unwrap();
        reply(socket, json!({"ok":true}));
        assert_eq!(sender.join().unwrap(), Err(Error::Journal));
    });
    assert_eq!(l.state(Instant::now()), State::Unconfirmed);
    drop(host);
    let restored = open(&base, &path);
    assert_eq!(
        restored.complete(&mut lease(3), report()),
        Err(Error::Unconfirmed)
    );
    assert!(listener.accept().is_err());
}

#[test]
fn definitive_host_409_rejection_releases_completion_journal_fence() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.sqlite");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let host = open(&base, &path);
    let mut l = lease(3);
    thread::scope(|s| {
        let sender = s.spawn(|| host.complete(&mut l, report()));
        let (_, _, mut socket) = read_request(&listener);
        let body = r#"{"error":"lease expired"}"#;
        write!(
            socket,
            "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
        assert_eq!(sender.join().unwrap(), Err(Error::Status(409)));
    });
    assert_eq!(l.state(Instant::now()), State::Lost);
    assert!(host.pending_completions(WORKER).unwrap().is_empty());
}

#[cfg(target_os = "linux")]
#[path = "draft_roundtrip.rs"]
mod draft_roundtrip;
