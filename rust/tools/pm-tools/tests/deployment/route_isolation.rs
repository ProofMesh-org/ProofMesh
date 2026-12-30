#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires Caddy; CI runs the ignored deployment tests explicitly"]
fn public_metrics_denied() {
    use std::{
        io::{BufRead, BufReader, Write},
        net::{TcpListener, TcpStream},
        time::{Duration, Instant},
    };
    let dir = tempfile::tempdir().unwrap();
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut server = CaddyServer(
        caddy()
            .args(["run", "--adapter", "caddyfile", "--config"])
            .arg(root().join("deploy/Caddyfile.example"))
            .env("PROOFMESH_DOMAIN", format!("http://{addr}"))
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .env(
                "CADDY_ADMIN",
                format!("unix/{}/admin.sock", dir.path().display()),
            )
            .env(
                "PROOFMESH_ENGINE_UPSTREAM",
                format!("unix/{}/engine.sock", dir.path().display()),
            )
            .env(
                "PROOFMESH_WEB_UPSTREAM",
                format!("unix/{}/web.sock", dir.path().display()),
            )
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    let mut socket = loop {
        if let Ok(conn) = TcpStream::connect_timeout(&addr, Duration::from_millis(300)) {
            break conn;
        }
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "Caddy exited before serving requests"
        );
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "Caddy startup timeout"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        socket,
        "GET /metrics HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    BufReader::new(socket).read_line(&mut response).unwrap();
    assert!(
        matches!(response.split_whitespace().nth(1), Some("403" | "404")),
        "{response}"
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires Caddy; CI runs the ignored deployment tests explicitly"]
fn draft_routes_and_internal_isolation() {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::{SocketAddr, TcpListener, TcpStream},
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        time::{Duration, Instant},
    };
    struct MockUpstream {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }
    impl Drop for MockUpstream {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = TcpStream::connect(self.addr);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }
    fn spawn_mock(label: &'static str) -> MockUpstream {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = conn else { continue };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_owned();
                let path = parts.next().unwrap_or("").to_owned();
                let mut auth = String::new();
                let mut dispatch_id = String::new();
                let mut host = String::new();
                let mut content_len: usize = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        let k = k.trim().to_ascii_lowercase();
                        let v = v.trim();
                        match k.as_str() {
                            "authorization" => auth = v.to_owned(),
                            "x-pm-dispatch-id" => dispatch_id = v.to_owned(),
                            "host" => host = v.to_owned(),
                            "content-length" => content_len = v.parse().unwrap_or(0),
                            _ => {}
                        }
                    }
                }
                let mut body_buf = vec![0u8; content_len];
                if content_len > 0 && reader.read_exact(&mut body_buf).is_err() {
                    continue;
                }
                let mut body = format!("{label}:{method}:{path}:{auth}:{host}:{}", body_buf.len());
                if !dispatch_id.is_empty() {
                    body.push_str(&dispatch_id);
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            }
        });
        MockUpstream {
            addr,
            stop,
            handle: Some(handle),
        }
    }
    fn send(addr: SocketAddr, req: &str) -> (u16, String, String) {
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        if let Err(err) = stream.write_all(req.as_bytes()) {
            assert!(
                matches!(
                    err.kind(),
                    std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                ),
                "unexpected write error: {err}"
            );
        }
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => bytes.extend_from_slice(&chunk[..n]),
                Err(err)
                    if err.kind() == std::io::ErrorKind::ConnectionReset && !bytes.is_empty() =>
                {
                    break;
                }
                Err(err) => panic!("unexpected read error: {err}"),
            }
        }
        let raw = String::from_utf8_lossy(&bytes);
        let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
        let status: u16 = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (status, head.to_owned(), body.to_owned())
    }

    let draft_mock = spawn_mock("draft");
    let web_mock = spawn_mock("web");
    let dir = tempfile::tempdir().unwrap();
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut server = CaddyServer(
        caddy()
            .args(["run", "--adapter", "caddyfile", "--config"])
            .arg(root().join("deploy/Caddyfile.example"))
            .env("PROOFMESH_DOMAIN", format!("http://{addr}"))
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .env(
                "CADDY_ADMIN",
                format!("unix/{}/admin.sock", dir.path().display()),
            )
            .env(
                "PROOFMESH_ENGINE_UPSTREAM",
                format!("unix/{}/engine.sock", dir.path().display()),
            )
            .env("PROOFMESH_WEB_UPSTREAM", web_mock.addr.to_string())
            .env("PROOFMESH_DRAFT_UPSTREAM", draft_mock.addr.to_string())
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    loop {
        if TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok() {
            break;
        }
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "Caddy exited before serving requests"
        );
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "Caddy startup timeout"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    // 1. /internal and /internal/* must return 404 publicly (never leak to Web SPA or draft server).
    for (method, path) in [
        ("GET", "/internal"),
        ("GET", "/internal/drafts/test"),
        ("POST", "/internal/drafts"),
    ] {
        let req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        let (status, head, body) = send(addr, &req);
        assert_eq!(status, 404, "{method} {path}: {head}\n{body}");
    }

    // 2. All unified worker routes proxy POST with Authorization and Host intact.
    for path in [
        "/v1/capacity",
        "/v1/resource-claim",
        "/v1/dispatch-ack",
        "/v1/start",
        "/v1/decline",
        "/v1/claim",
        "/v1/payload",
        "/v1/runner-payload",
        "/v1/renew",
        "/v1/complete",
        "/v1/enroll",
        "/v1/draft/enroll",
        "/v1/draft/plan",
    ] {
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer pmt_test_token\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        );
        let (status, head, body) = send(addr, &req);
        assert_eq!(status, 200, "POST {path}: {head}\n{body}");
        assert_eq!(
            body,
            format!("draft:POST:{path}:Bearer pmt_test_token:{addr}:2")
        );
    }

    // Losing the operation ID on any of these POSTs strands a committed lease.
    let operation = "0123456789abcdef0123456789abcdef";
    for path in ["/v1/resource-claim", "/v1/dispatch-ack", "/v1/start"] {
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nX-PM-Dispatch-Id: {operation}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let (status, head, body) = send(addr, &req);
        assert_eq!(status, 200, "{path}: {head}");
        assert_eq!(body, format!("draft:POST:{path}::{addr}:0{operation}"));
    }

    // 3. Non-POST methods on worker routes are denied with 405 and Allow: POST.
    for (method, path) in [
        ("GET", "/v1/capacity"),
        ("GET", "/v1/resource-claim"),
        ("GET", "/v1/dispatch-ack"),
        ("PUT", "/v1/start"),
        ("DELETE", "/v1/decline"),
        ("GET", "/v1/runner-payload"),
        ("GET", "/v1/enroll"),
        ("GET", "/v1/draft/enroll"),
        ("HEAD", "/v1/draft/plan"),
        ("PUT", "/v1/claim"),
        ("DELETE", "/v1/complete"),
    ] {
        let req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        let (status, head, _) = send(addr, &req);
        assert_eq!(status, 405, "{method} {path}: {head}");
        assert!(
            head.lines().any(|l| l.eq_ignore_ascii_case("allow: post")),
            "missing Allow: POST for {method} {path}: {head}"
        );
    }

    // 4. Request body limit on worker routes is 65536 bytes (64 KiB, MAX_BODY_BYTES).
    let ok_payload = "x".repeat(65_536);
    let req_ok = format!(
        "POST /v1/draft/enroll HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ok_payload}",
        ok_payload.len()
    );
    let (status, head, body) = send(addr, &req_ok);
    assert_eq!(status, 200, "65536B worker body: {head}\n{body}");
    assert_eq!(body, format!("draft:POST:/v1/draft/enroll::{addr}:65536"));

    let too_big = "x".repeat(65_537);
    let req_big = format!(
        "POST /v1/draft/enroll HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{too_big}",
        too_big.len()
    );
    let (status, head, _) = send(addr, &req_big);
    assert_eq!(status, 413, "65537B worker body must fail with 413: {head}");

    // 5. Non-allowlisted /v1/* paths (internal Host queue/stats/admin endpoints) return 404.
    for path in [
        "/v1",
        "/v1/other",
        "/v1/enqueue",
        "/v1/enqueue-lean",
        "/v1/enqueue-runner",
        "/v1/status",
        "/v1/stats",
        "/v1/workers/unquarantine",
        "/v1/capacity/extra",
        "/v1/dispatch-ack/extra",
        "/v1/draft/enroll/extra",
    ] {
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer pmt_test_token\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        );
        let (status, head, body) = send(addr, &req);
        assert_eq!(status, 404, "POST {path}: {head}\n{body}");
        assert!(
            !body.starts_with("draft:") && !body.starts_with("web:"),
            "non-allowlisted {path} leaked to upstream: {body}"
        );
    }
}
