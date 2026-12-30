use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub(super) struct VerifierStub {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl VerifierStub {
    pub(super) fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind verifier stub");
        let addr = listener.local_addr().expect("read verifier stub address");
        listener
            .set_nonblocking(true)
            .expect("set verifier stub nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            const MAX_REQUEST_BYTES: usize = 64 * 1024;
            while !thread_stop.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("set verifier stub read timeout");
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                let mut header_end = None;
                while header_end.is_none() && request.len() < MAX_REQUEST_BYTES {
                    let Ok(read) = stream.read(&mut buffer) else {
                        break;
                    };
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    header_end = request.windows(4).position(|window| window == b"\r\n\r\n");
                }
                let content_length = header_end
                    .and_then(|end| {
                        request[..end]
                            .split(|byte| *byte == b'\n')
                            .find_map(|line| {
                                let line = std::str::from_utf8(line).ok()?.trim();
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                    })
                    .unwrap_or(0);
                let body_start = header_end.map_or(request.len(), |end| end + 4);
                let body_end = body_start.saturating_add(content_length);
                while header_end.is_some()
                    && request.len() < body_end
                    && request.len() < MAX_REQUEST_BYTES
                {
                    let Ok(read) = stream.read(&mut buffer) else {
                        break;
                    };
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                }
                let body = header_end
                    .filter(|_| content_length <= MAX_REQUEST_BYTES)
                    .filter(|_| request.len() >= body_end)
                    .and_then(|_| {
                        serde_json::from_slice::<Value>(&request[body_start..body_end]).ok()
                    });
                let valid = body.is_some();
                let response = if let Some(body) = body {
                    let request_id = body["request"]["request_id"]
                        .as_str()
                        .unwrap_or("stub-request");
                    json!({"status":"enqueued","request_id":request_id}).to_string()
                } else {
                    json!({"error":"invalid request"}).to_string()
                };
                let status = if valid { "200 OK" } else { "400 Bad Request" };
                let wire = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}",
                    response.len()
                );
                let _ = stream.write_all(wire.as_bytes());
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    pub(super) fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for VerifierStub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
