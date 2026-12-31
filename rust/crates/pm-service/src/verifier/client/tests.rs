use super::*;
use std::{
    collections::VecDeque,
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
    thread,
};

pub(super) fn sample_request() -> VerifierRequestEnvelope {
    VerifierRequestEnvelope {
        schema_version: 1,
        request_id: "pmjob-0123456789abcdef0123456789abcdef".into(),
        project_id: "alpha".into(),
        bench_id: "lean4-proof".into(),
        manifest_version: "1".into(),
        work_id: "node-1".into(),
        work_version: 1,
        delivery_id: "vj_0123456789abcdef0123456789abcdef".into(),
        capability: "lean4:l1".into(),
        environment_id: "lean436".into(),
        content_sha256: "a".repeat(64),
    }
}

pub(crate) fn sign_view(req: &VerifierRequestEnvelope, receipt: &Value, key: &str) -> Value {
    let payload = receipt.to_string();
    let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes()).unwrap();
    mac.update(SIGNING_DOMAIN);
    mac.update(payload.as_bytes());
    json!({
        "state": "completed",
        "attempts": 1,
        "request": req,
        "signed": {
            "payload": payload,
            "mac": hex::encode(mac.finalize().into_bytes()),
        }
    })
}

#[derive(Debug, Clone)]
pub(super) struct RecordedHttpRequest {
    pub(super) method: String,
    pub(super) path: String,
    pub(super) auth: Option<String>,
    pub(super) verifier_channel: Option<String>,
    pub(super) verifier_resume: Option<String>,
    pub(super) body: String,
}

pub(super) fn spawn_scripted_http_server(
    responses: Vec<(u16, String)>,
) -> (
    String,
    Arc<Mutex<Vec<RecordedHttpRequest>>>,
    thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_bg = Arc::clone(&recorded);
    let mut queue = VecDeque::from(responses);

    let handle = thread::spawn(move || {
        while let Some((status, resp_body)) = queue.pop_front() {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let header_end = loop {
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0, "unexpected EOF reading HTTP headers");
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let header_str = std::str::from_utf8(&raw[..header_end]).unwrap().to_owned();
            let mut lines = header_str.lines();
            let req_line = lines.next().unwrap();
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap().to_owned();
            let path = parts.next().unwrap().to_owned();
            let mut content_length = 0usize;
            let mut auth = None;
            let mut verifier_channel = None;
            let mut verifier_resume = None;
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    let k_low = k.trim().to_ascii_lowercase();
                    if k_low == "content-length" {
                        content_length = v.trim().parse().unwrap_or(0);
                    } else if k_low == "authorization" {
                        auth = Some(v.trim().to_owned());
                    } else if k_low == "x-proofmesh-verifier-channel" {
                        verifier_channel = Some(v.trim().to_owned());
                    } else if k_low == "x-proofmesh-verifier-resume" {
                        verifier_resume = Some(v.trim().to_owned());
                    }
                }
            }
            while raw.len() < header_end + content_length {
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0, "unexpected EOF reading HTTP body");
                raw.extend_from_slice(&buf[..n]);
            }
            let body =
                String::from_utf8(raw[header_end..header_end + content_length].to_vec()).unwrap();
            recorded_bg.lock().unwrap().push(RecordedHttpRequest {
                method,
                path,
                auth,
                verifier_channel,
                verifier_resume,
                body,
            });

            let reason = match status {
                200 => "OK",
                404 => "Not Found",
                409 => "Conflict",
                _ => "Error",
            };
            let reply = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            stream.write_all(reply.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
    });

    (
        format!("http://127.0.0.1:{}", addr.port()),
        recorded,
        handle,
    )
}

mod enqueue;
mod receipts;
mod same_host;
