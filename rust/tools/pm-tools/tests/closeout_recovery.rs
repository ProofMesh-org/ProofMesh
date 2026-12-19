//! Fault injection against the actual worker binary and an in-memory Host.
use pm_tools::closeout_ledger::{LedgerGuard, SharedLedger};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    process::Command,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

#[derive(Default)]
struct Host {
    events: Vec<Value>,
    leased: bool,
    lock: Option<LedgerGuard>,
    done: bool,
}

fn exercise(fault: &'static str) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::write(dir.join("credential"), "local-fixture").unwrap();
    let ledger = dir.join("shared-ledger.json");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let shared = Arc::new(Mutex::new(Host::default()));
    let state = shared.clone();
    let path = ledger.clone();
    let server = thread::spawn(move || {
        while !state.lock().unwrap().done {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(2));
                continue;
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&stream);
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let mut len = 0;
            for line in reader.by_ref().lines() {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = n.trim().parse().unwrap();
                }
            }
            let mut s = state.lock().unwrap();
            let response=if request.starts_with("GET /api/health"){
                json!({"member_id":"member"})
            }else if request.starts_with("GET /api/research/projects"){
                json!({"projects":[{"project_id":"parity-725","version":"v1","status":"active",
                    "binding_status":"configured","task_bindings":[{"task_id":"T","enabled":true,
                    "node_scope":[],"max_concurrent":1,"allowed_work_types":["exploration"]}]}]})
            }else{
                let mut buf=vec![0;len];
                reader.read_exact(&mut buf).unwrap();
                let rpc:Value=serde_json::from_slice(&buf).unwrap();
                let params=&rpc["params"];
                let args=&params["arguments"];
                let result=match params["name"].as_str().unwrap(){
                    "list_exploration"=>{
                        let since=args["since_id"].as_u64().unwrap();
                        let mut events=Vec::new();
                        if fault=="paging" && args.get("work_id").is_some(){
                            for i in since+1..=200 {
                                events.push(json!({"event_id":i,"kind":"old","work_id":1}));
                            }
                        }
                        events.extend(s.events.iter().filter(|e|e["event_id"].as_u64().unwrap()>since).cloned());
                        events.truncate(100);
                        json!({"events":events,"orders":[{"work_id":1,"version":7,"node_id":"N","direction":"A",
                            "status":if s.leased {"LEASED"}else{"OPEN"},"operator":"member","agent":"member:w","epoch":1}]})
                    }
                    "read_exploration_context"=>json!({"target":{"node_id":"N","version":if fault=="version"{8}else{7}}}),
                    "claim_exploration"|"publish_exploration"=>{
                        let kind=args["category"].as_str().unwrap_or("claimed");
                        if kind=="claimed"{s.leased=true;}
                        if kind=="handoff" {
                            s.leased=false;
                            if fault=="lock" {s.lock=Some(LedgerGuard::acquire(&path).unwrap());}
                        }
                        let id=s.events.len()+201;
                        let event=json!({"work_id":1,"epoch":1,"agent":"member:w","kind":kind,"event_id":id,"content":args["content"]});
                        s.events.push(event.clone());
                        if fault==kind {continue;}
                        event
                    }
                    op=>panic!("unexpected {op}"),
                };
                json!({"jsonrpc":"2.0","id":rpc["id"],"result":{"content":[{"type":"text","text":result.to_string()}]}})
            }.to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response.len(),
                response
            )
            .unwrap();
        }
    });
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_closeout-worker"))
            .env("NO_PROXY", "127.0.0.1")
            .env("no_proxy", "127.0.0.1")
            .args([
                "once",
                "--allow-write",
                "--drill",
                "--local-ledger-only",
                "--max-calls",
                "40",
                "--instance-id",
                "member:w",
                "--server",
                &format!("http://{addr}"),
                "--state-dir",
            ])
            .arg(dir)
            .arg("--token-file")
            .arg(dir.join("credential"))
            .output()
            .unwrap()
    };
    let first = run();
    shared.lock().unwrap().lock = None;
    let retry = if matches!(fault, "version" | "paging") {
        None
    } else {
        Some(run())
    };
    shared.lock().unwrap().done = true;
    server.join().unwrap();
    let s = shared.lock().unwrap();
    assert_eq!(
        first.status.success(),
        fault == "paging",
        "{fault}: {first:?}"
    );
    if fault == "version" {
        assert!(String::from_utf8_lossy(&first.stderr).contains("target identity/version mismatch"));
        assert_eq!(s.events.len(), 1);
        assert!(!ledger.exists());
        return;
    }
    if let Some(output) = retry {
        assert!(output.status.success(), "{fault}: {output:?}");
    }
    let kinds: Vec<_> = s
        .events
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["claimed", "observation", "complete", "handoff"]);
    let rows = SharedLedger::load(&ledger).unwrap().deliveries;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].event_ids, [201, 202, 203, 204]);
}
#[test]
fn lost_responses_and_ledger_contention_are_recoverable() {
    for kind in ["claimed", "observation", "complete", "handoff", "lock"] {
        exercise(kind);
    }
}
#[test]
fn claim_readback_pages_past_old_events() {
    exercise("paging");
}
#[test]
fn mismatched_target_stops_publication() {
    exercise("version");
}
