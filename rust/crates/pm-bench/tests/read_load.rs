use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::Command;
use std::thread;
use std::time::Duration;

#[test]
fn read_load_times_complete_responses_and_distinguishes_short_reads() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        for stream in listener.incoming().take(pm_bench::READ_ROUTES.len()) {
            let mut stream = stream.unwrap();
            let mut lines = BufReader::new(&stream).lines();
            let request = lines.next().unwrap().unwrap();
            let path = request.split_whitespace().nth(1).unwrap();
            for line in lines {
                if line.unwrap().is_empty() {
                    break;
                }
            }

            let (status, body, length) = match path {
                "/api/runtime" => ("200 OK", "{}", 2),
                "/api/health" => ("401 Unauthorized", "denied", 6),
                "/api/cluster/live?public=1" => ("200 OK", "{", 2),
                "/api/tasks" => ("401 Unauthorized", "den", 6),
                "/api/models/tiers" => ("200 OK", "{", 1),
                "/api/site-notices" => ("503 Unavailable", "{}", 2),
                _ => panic!("unexpected route {path}"),
            };
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                 Content-Length: {length}\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            if matches!(path, "/api/runtime" | "/api/health") {
                // Delay only the body, well beyond the lower bound checked below.
                thread::sleep(Duration::from_millis(100));
            }
            stream.write_all(body.as_bytes()).unwrap();
        }
    });

    let output = Command::new(env!("CARGO_BIN_EXE_read_load"))
        .env("BENCH_BASE_URL", format!("http://{addr}"))
        .env("BENCH_WORKERS", "1")
        .env("BENCH_OPS", "1")
        .env_remove("BENCH_MEMBER_TOKEN")
        .env("NO_PROXY", "127.0.0.1")
        .output()
        .unwrap();
    let report = String::from_utf8(output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(1), "{report}");
    assert_eq!(report.lines().count(), pm_bench::READ_ROUTES.len() + 1);
    for line in report.lines().skip(1) {
        let columns: Vec<_> = line.split_whitespace().collect();
        // ops, ok, mismatch, transport
        match columns[0] {
            "/api/runtime" | "/api/health" => {
                assert_eq!(columns[1..5], ["1", "1", "0", "0"], "{line}");
                assert!(columns[6].parse::<f64>().unwrap() >= 75.0, "{line}");
            }
            "/api/cluster/live?public=1" | "/api/tasks" => {
                assert_eq!(columns[1..5], ["1", "0", "0", "1"], "{line}");
            }
            "/api/models/tiers" | "/api/site-notices" => {
                assert_eq!(columns[1..5], ["1", "0", "1", "0"], "{line}");
            }
            _ => panic!("unexpected row {line}"),
        }
    }
    server.join().unwrap();
}
