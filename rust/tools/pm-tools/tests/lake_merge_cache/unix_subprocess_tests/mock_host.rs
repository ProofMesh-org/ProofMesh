use super::SYNTHETIC_KEY;
use pm_domain::{MultiMergePendingTask, MultiMergeSettleResponse, SignedMultiMergeReceipt};
use pm_service::verifier::verify_multi_merge_receipt;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

pub(super) fn serve_two_cycles(ndjson: String) -> (String, thread::JoinHandle<Vec<Value>>) {
    let pending = vec![MultiMergePendingTask {
        task_id: "L-cache-daemon".into(),
        module_name: "Demo.Cache".into(),
        merge_version: 1,
        status: "ACTIVE".into(),
        node_count: 1,
        estimated_bytes: 256,
    }];
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let settled = Arc::new(Mutex::new(Vec::<Value>::new()));
    let settled_srv = Arc::clone(&settled);
    let handle = thread::spawn(move || {
        // 2 cycles x 3 requests = 6 requests (GET tasks, GET export, POST settle).
        for _ in 0..6 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut req_line = String::new();
            reader.read_line(&mut req_line).unwrap();
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap_or("");
            let path = parts.next().unwrap_or("");

            let mut content_len = 0usize;
            loop {
                let mut h = String::new();
                reader.read_line(&mut h).unwrap();
                let trimmed = h.trim();
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0u8; content_len];
            if content_len > 0 {
                reader.read_exact(&mut body).unwrap();
            }

            let (status, ctype, resp_body) = match (method, path) {
                ("GET", "/internal/multi-merge/tasks") => (
                    "200 OK",
                    "application/json",
                    serde_json::json!({ "tasks": pending }).to_string(),
                ),
                ("GET", p)
                    if p.starts_with("/internal/multi-merge/tasks/L-cache-daemon/export") =>
                {
                    ("200 OK", "application/x-ndjson", ndjson.clone())
                }
                ("POST", "/internal/multi-merge/tasks/L-cache-daemon/settle") => {
                    let signed: SignedMultiMergeReceipt = serde_json::from_slice(&body).unwrap();
                    let payload = verify_multi_merge_receipt(&signed, SYNTHETIC_KEY, &[]).unwrap();
                    settled_srv
                        .lock()
                        .unwrap()
                        .push(serde_json::to_value(&payload).unwrap());
                    (
                        "200 OK",
                        "application/json",
                        serde_json::to_string(&MultiMergeSettleResponse {
                            ok: true,
                            applied: true,
                            task_id: payload.task_id,
                            merge_version: payload.merge_version,
                            status: "PREFLIGHT_PASSED".into(),
                            manifest_sha256: payload.manifest_sha256,
                        })
                        .unwrap(),
                    )
                }
                _ => ("404 Not Found", "application/json", "{}".into()),
            };
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                resp_body.len()
            );
            stream.write_all(header.as_bytes()).unwrap();
            stream.write_all(resp_body.as_bytes()).unwrap();
        }
        settled_srv.lock().unwrap().clone()
    });
    (addr, handle)
}
