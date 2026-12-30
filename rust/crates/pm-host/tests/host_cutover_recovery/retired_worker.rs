//! Exercise the HTTP/1.1 connection, including the POST following a retired route.
//! A fresh connection or an automatic retry would hide the original regression.
use super::*;
use std::{
    io::{BufRead, BufReader},
    net::TcpStream,
    os::unix::net::UnixStream,
};

const TIMEOUT: Duration = Duration::from_secs(5);

struct Proxy(Child);

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn headers(stream: &mut impl BufRead, status: u16) -> String {
    let mut text = String::new();
    while !text.ends_with("\r\n\r\n") {
        assert!(stream.read_line(&mut text).unwrap() > 0, "early EOF");
    }
    assert!(text.starts_with(&format!("HTTP/1.1 {status} ")), "{text}");
    text.to_ascii_lowercase()
}

fn json_response(stream: &mut impl BufRead, status: u16) -> Value {
    let head = headers(stream, status);
    let len: u64 = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length: "))
        .expect("fixed-length Host JSON")
        .parse()
        .unwrap();
    assert!(
        (1..=1024 * 1024).contains(&len),
        "invalid JSON length: {len}"
    );
    // Keep the next response on this connection outside the JSON reader.
    let mut body = stream.take(len);
    let reply = serde_json::from_reader(&mut body).unwrap();
    assert_eq!(body.limit(), 0, "truncated Host JSON");
    reply
}

fn check_mcp(stream: &mut BufReader<impl Read + Write>, host: &Host) {
    let body = r#"{"jsonrpc":"2.0","method":"tools/list","id":890}"#;
    write!(
        stream.get_mut(),
        "POST /mcp HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        host.token(MEMBER),
        body.len()
    )
    .unwrap();
    let reply = json_response(stream, 200);
    assert_eq!(reply["id"], 890);
    assert!(!reply["result"]["tools"].as_array().unwrap().is_empty());
}

fn mixed_requests(stream: impl Read + Write, host: &Host) {
    let mut stream = BufReader::new(stream);
    for (path, code) in [
        ("heartbeat", "route_retired"),
        ("jobs/claim", "route_not_taken_over"),
    ] {
        let writer = stream.get_mut();
        write!(
            writer,
            "POST /api/verifiers/{path} HTTP/1.1\r\nHost: localhost\r\n\
             Content-Length: 380000\r\n\r\n"
        )
        .unwrap();
        writer.write_all(&[b'x'; 4096]).unwrap();
        thread::sleep(Duration::from_millis(10));
        writer.write_all(&vec![b'x'; 380_000 - 4096]).unwrap();
        assert_eq!(json_response(&mut stream, 404)["error"], code);
        check_mcp(&mut stream, host);
    }
}

fn connect(host: &Host) -> TcpStream {
    let socket = TcpStream::connect_timeout(&host.addr, TIMEOUT).unwrap();
    socket.set_read_timeout(Some(TIMEOUT)).unwrap();
    socket.set_write_timeout(Some(TIMEOUT)).unwrap();
    socket
}

fn saturate_drains(host: &Host, normal: impl Read + Write) {
    // Hyper emits 100 only once the handler polls the body. Wait for those
    // acknowledgements instead of guessing when the 16 permits are in use.
    let mut clients: Vec<_> = (0..17).map(|_| BufReader::new(connect(host))).collect();
    let (overflow, pending) = clients.split_last_mut().unwrap();
    let request = b"POST /api/verifiers/heartbeat HTTP/1.1\r\nHost: localhost\r\n\
                    Expect: 100-continue\r\nContent-Length: 1024\r\n\r\n";
    for stream in &mut *pending {
        stream.get_mut().write_all(request).unwrap();
    }
    for stream in &mut *pending {
        headers(stream, 100);
    }
    overflow.get_mut().write_all(request).unwrap();
    assert!(headers(overflow, 404).contains("\r\nconnection: close\r\n"));
    check_mcp(&mut BufReader::new(normal), host);
    // Withhold the promised bytes. All active drains must time out and close.
    for stream in pending {
        assert!(headers(stream, 404).contains("\r\nconnection: close\r\n"));
    }
}

#[tokio::test]
async fn retired_worker_stalled_and_full_drains_preserve_mcp() {
    run_fixture(|dsn, _pool, schema, verifier_url| async move {
        let host = Host::start(&dsn, &schema, &verifier_url).await;
        saturate_drains(&host, connect(&host));
        mixed_requests(connect(&host), &host);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires Caddy; CI runs this with the deployment tests"]
async fn retired_worker_then_mcp_on_one_caddy_connection() {
    run_fixture(|dsn, _pool, schema, verifier_url| async move {
        let host = Host::start(&dsn, &schema, &verifier_url).await;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("proxy.sock");
        std::fs::write(
            dir.path().join("Caddyfile"),
            format!(
                "{{\n admin off\n}}\nhttp://:8080 {{\n bind unix/{}\n reverse_proxy {}\n}}\n",
                socket.display(),
                host.addr
            ),
        )
        .unwrap();
        let mut proxy = Proxy(
            Command::new(env::var_os("CADDY_BIN").unwrap_or_else(|| "caddy".into()))
                .args(["run", "--config", "Caddyfile", "--adapter", "caddyfile"])
                .current_dir(dir.path())
                .env("XDG_CONFIG_HOME", dir.path())
                .env("XDG_DATA_HOME", dir.path())
                .spawn()
                .unwrap(),
        );
        let start = Instant::now();
        let stream = loop {
            if let Ok(stream) = UnixStream::connect(&socket) {
                break stream;
            }
            assert!(proxy.0.try_wait().unwrap().is_none() && start.elapsed() < TIMEOUT);
            sleep(Duration::from_millis(10)).await;
        };
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(TIMEOUT)).unwrap();
        saturate_drains(&host, &stream);
        mixed_requests(stream, &host);
    })
    .await;
}
