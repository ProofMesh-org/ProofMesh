#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires Caddy; CI runs the ignored deployment tests explicitly"]
fn caddy_http2_early_response_with_timeouts_does_not_panic() {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::{TcpListener, TcpStream},
        process::{Child, Stdio},
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        thread,
        time::{Duration, Instant},
    };
    use wait_timeout::ChildExt;

    struct EarlyResponseBackend {
        addr: std::net::SocketAddr,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl Drop for EarlyResponseBackend {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = TcpStream::connect(self.addr);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn spawn_early_response_backend() -> EarlyResponseBackend {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                    continue;
                }
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                        break;
                    }
                }
                let path = request_line.split_whitespace().nth(1).unwrap_or("/");
                let (status, reason) = if path == "/health" {
                    ("200", "OK")
                } else {
                    ("401", "Unauthorized")
                };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        EarlyResponseBackend {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn curl_request(url: &str, protocol: &str) -> (String, std::process::Output) {
        let output = Command::new("curl")
            .args([
                "--silent",
                "--show-error",
                "--insecure",
                "--noproxy",
                "*",
                protocol,
                "--connect-timeout",
                "3",
                "--max-time",
                "10",
                "--output",
                "/dev/null",
                "--write-out",
                "%{http_code}:%{http_version}",
                url,
            ])
            .output()
            .unwrap();
        (String::from_utf8_lossy(&output.stdout).into_owned(), output)
    }

    fn wait_for_health(url: &str, protocol: &str, expected_version: &str) {
        let started = Instant::now();
        loop {
            let (result, output) = curl_request(url, protocol);
            if output.status.success() && result == format!("200:{expected_version}") {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "Caddy did not serve {protocol} health successfully: {result}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn wait_for_child(child: &mut Child) {
        match child.wait_timeout(Duration::from_secs(15)).unwrap() {
            Some(status) => {
                assert!(status.success(), "streaming curl request failed: {status}");
                let mut output = String::new();
                child
                    .stdout
                    .take()
                    .unwrap()
                    .read_to_string(&mut output)
                    .unwrap();
                // Caddy can surface 502 when it cancels the upstream body copy after
                // receiving this early 400/401 response. The process-liveness check
                // below is the regression assertion for the HTTP/2 panic path.
                assert!(
                    matches!(output.as_str(), "400" | "401" | "502"),
                    "early response status was {output:?}"
                );
            }
            None => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("streaming HTTP/2 curl request did not finish");
            }
        }
    }

    let backend = spawn_early_response_backend();
    let dir = tempfile::tempdir().unwrap();
    let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);
    let certificate = dir.path().join("localhost.crt");
    let private_key = dir.path().join("localhost.key");
    let certificate_status = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=localhost",
            "-addext",
            "subjectAltName=DNS:localhost,IP:127.0.0.1",
            "-keyout",
            private_key.to_str().unwrap(),
            "-out",
            certificate.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        certificate_status.status.success(),
        "openssl could not generate the test certificate: {}",
        String::from_utf8_lossy(&certificate_status.stderr)
    );
    let caddyfile = dir.path().join("Caddyfile");
    fs::write(
        &caddyfile,
        format!(
            "{{\n    admin off\n    auto_https off\n    servers :{} {{\n        timeouts {{\n            read_header 10s\n            read_body 3s\n            idle 10s\n        }}\n    }}\n}}\nhttps://localhost:{} {{\n    tls {} {}\n    reverse_proxy {}\n}}\n",
            proxy_addr.port(),
            proxy_addr.port(),
            certificate.display(),
            private_key.display(),
            backend.addr
        ),
    )
    .unwrap();
    let mut caddy_process = caddy()
        .args(["run", "--adapter", "caddyfile", "--config"])
        .arg(&caddyfile)
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let caddy_pid = caddy_process.id();
    let base_url = format!("https://localhost:{}", proxy_addr.port());
    wait_for_health(&format!("{base_url}/health"), "--http2", "2");

    let mut children = Vec::new();
    let mut writers = Vec::new();
    for _ in 0..24 {
        let mut child = Command::new("curl")
            .args([
                "--silent",
                "--show-error",
                "--insecure",
                "--noproxy",
                "*",
                "--http2",
                "--request",
                "POST",
                "--header",
                "Content-Type: application/octet-stream",
                "--data-binary",
                "@-",
                "--max-time",
                "10",
                "--output",
                "/dev/null",
                "--write-out",
                "%{http_code}",
                &format!("{base_url}/early"),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        writers.push(thread::spawn(move || {
            let chunk = vec![b'x'; 16 * 1024];
            for _ in 0..64 {
                if input.write_all(&chunk).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }));
        children.push(child);
    }
    for child in &mut children {
        wait_for_child(child);
    }
    for writer in writers {
        writer.join().unwrap();
    }

    assert!(
        caddy_process.try_wait().unwrap().is_none(),
        "Caddy exited after concurrent early HTTP/2 responses"
    );
    assert_eq!(
        caddy_process.id(),
        caddy_pid,
        "Caddy PID changed unexpectedly"
    );
    wait_for_health(&format!("{base_url}/health"), "--http2", "2");
    wait_for_health(&format!("{base_url}/health"), "--http1.1", "1.1");
}
