use pm_tools::host_contract::check_host_contract;
use std::process::Command;

#[test]
fn library_rejects_invalid_inputs_without_network_access() {
    for (base, member, verifier, expected) in [
        ("ftp://127.0.0.1", "m", "v", "Host base URL must be HTTP(S)"),
        (
            "http://user@127.0.0.1",
            "m",
            "v",
            "Host base URL must be HTTP(S)",
        ),
        (
            "http://127.0.0.1?x=1",
            "m",
            "v",
            "Host base URL must be HTTP(S)",
        ),
        (
            "http://127.0.0.1",
            "",
            "v",
            "use distinct member and verifier tokens",
        ),
        (
            "http://127.0.0.1",
            "same",
            "same",
            "use distinct member and verifier tokens",
        ),
    ] {
        let error = check_host_contract(base, member, verifier).unwrap_err();
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn cli_reports_missing_fixture_credentials_without_contacting_a_host() {
    let output = Command::new(env!("CARGO_BIN_EXE_check-host-contract"))
        .args(["--base-url", "http://127.0.0.1:1"])
        .env_remove("PROOFMESH_CONTRACT_MEMBER_TOKEN")
        .env_remove("PROOFMESH_CONTRACT_VERIFIER_TOKEN")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "FAIL use distinct member and verifier tokens\n"
    );
    assert!(output.stdout.is_empty());
}

use serde_json::{json, Value};
use std::{
    env,
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    thread,
};

const MEMBER: &str = "fixture-member-abc";
const VERIFIER: &str = "fixture-verifier-def";
const LIVE: &str = "/api/cluster/live?public=1";
struct Reply {
    path: &'static str,
    status: u16,
    token: Option<&'static str>,
    json: Value,
}
fn replies() -> Vec<Reply> {
    let task = json!({"task_id":"t", "module_name":"Demo", "status":"ACTIVE", "open_nodes":2});
    let live = json!({"runtime":{},"online":{"total_nodes":1},"outcomes":{"tasks_total":1},"tasks_summary":[task],"model_tiers_summary":{},"recent_activity":{"recent_notes":[]}});
    let error = json!({"error":"synthetic"});
    [
        ("/api/runtime", 200, None, json!({"service":"ProofMesh","version":"test","backend":"rust","api_mode":"headless","database_backend":"postgresql","public_dashboard":true,"auth_required":true})),
        ("/api/health", 401, None, error.clone()),
        ("/api/health", 200, Some(MEMBER), json!({"ok":true,"version":"test","backend":"rust","api_mode":"headless","database_backend":"postgresql","verifier_mode":"mock"})),
        (LIVE, 200, None, live), (LIVE, 304, None, Value::Null),
        ("/api/models/tiers", 200, None, json!({"sources":[],"tiers":{"basic":{"rank":1,"label":"Basic","models":[]}},"difficulty_target_rank":{}})),
        ("/api/site-notices",200,None,json!({"notices":[],"next_cursor":0})),
        ("/api/site-notices?unread=invalid",400,None,error.clone()),
        ("/api/tasks",401,None,error.clone()), ("/api/tasks",403,Some(VERIFIER),error.clone()),
        ("/api/tasks",200,Some(MEMBER),json!([task])), ("/api/tasks?ready_only=invalid",400,Some(MEMBER),error),
    ].into_iter().map(|(path,status,token,json)| Reply {path,status,token,json}).collect()
}

fn serve(stream: &mut TcpStream, reply: &Reply, bad_etag: bool) {
    let mut headers = BufReader::new(&*stream)
        .lines()
        .map(Result::unwrap)
        .take_while(|l| !l.is_empty());
    assert_eq!(
        headers.next().unwrap(),
        format!("GET /prefix{} HTTP/1.1", reply.path)
    );
    let headers: std::collections::HashMap<_, _> = headers
        .map(|l| {
            let (k, v) = l.split_once(':').unwrap();
            (k.to_lowercase(), v.trim().to_owned())
        })
        .collect();
    assert_eq!(headers.get("accept").unwrap(), "application/json");
    assert_eq!(
        headers.get("authorization"),
        reply.token.map(|t| format!("Bearer {t}")).as_ref()
    );
    assert_eq!(
        headers.get("if-none-match").map(String::as_str),
        (reply.status == 304).then_some("W/\"fixture\"")
    );
    let tag = if reply.path != LIVE {
        ""
    } else if bad_etag && reply.status == 304 {
        "ETag: \"different\"\r\n"
    } else {
        "ETag: W/\"fixture\"\r\n"
    };
    let body = if reply.status == 304 {
        String::new()
    } else {
        reply.json.to_string()
    };
    write!(stream,"HTTP/1.1 {} Fixture\r\nContent-Type: application/json; charset=utf-8\r\n{tag}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",reply.status,body.len()).unwrap();
}

#[test]
fn synthetic_http_contract_and_reference_parity() {
    for (case, expected) in [
        ("ok", ""),
        ("runtime", "/api/runtime field service must be str"),
        ("notes", "/api/cluster/live?public=1 returned private notes"),
        (
            "leak",
            "/api/cluster/live?public=1 exposed a configured test credential",
        ),
        (
            "etag",
            "/api/cluster/live?public=1 returned a different ETag with HTTP 304",
        ),
        ("tiers", "/api/models/tiers tier field rank must be int"),
        ("tasks", "/api/tasks omitted the expected task"),
        ("status", "GET /api/tasks expected HTTP 403, got 200"),
    ] {
        let mut clients = vec![Command::new(env!("CARGO_BIN_EXE_check-host-contract"))];
        if let Some(python) = env::var_os("PM_HOST_REFERENCE_PYTHON") {
            let reference = env::var_os("PM_REFERENCE_ROOT")
                .expect("set PM_REFERENCE_ROOT to the historical checkout");
            let mut cmd = Command::new(python);
            cmd.arg(
                Path::new(&reference)
                    .canonicalize()
                    .unwrap()
                    .join("scripts/check_host_contract.py"),
            );
            clients.push(cmd);
        }
        for mut client in clients {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let server = thread::spawn(move || {
                let mut replies = replies();
                let end = match case {
                    "runtime" => {
                        replies[0].json.as_object_mut().unwrap().remove("service");
                        1
                    }
                    "notes" => {
                        replies[3].json["recent_activity"]["recent_notes"] = json!(["private"]);
                        4
                    }
                    "leak" => {
                        replies[3].json["injected"] = json!(VERIFIER);
                        4
                    }
                    "etag" => 5,
                    "tiers" => {
                        replies[5].json["tiers"]["basic"]["rank"] = json!(true);
                        6
                    }
                    "tasks" => {
                        replies[10].json = json!([]);
                        11
                    }
                    "status" => {
                        replies[9].status = 200;
                        10
                    }
                    _ => 12,
                };
                for reply in replies.into_iter().take(end) {
                    let (mut stream, _) = listener.accept().unwrap();
                    serve(&mut stream, &reply, case == "etag");
                }
            });
            let out = client
                .args([
                    "--base-url",
                    &format!("http://{addr}/prefix/"),
                    "--task-id",
                    "t",
                ])
                .env("PROOFMESH_CONTRACT_MEMBER_TOKEN", MEMBER)
                .env("PROOFMESH_CONTRACT_VERIFIER_TOKEN", VERIFIER)
                .output()
                .unwrap();
            assert_eq!(
                out.status.code(),
                Some(i32::from(!expected.is_empty())),
                "{case} {client:?} {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim_end(),
                if expected.is_empty() {
                    "PASS ProofMesh Host contract (6 endpoints)"
                } else {
                    ""
                }
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stderr).trim_end(),
                if expected.is_empty() {
                    String::new()
                } else {
                    format!("FAIL {expected}")
                }
            );
            server.join().unwrap();
        }
    }
}
