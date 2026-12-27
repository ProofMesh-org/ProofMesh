use super::*;
use crate::profile::{self, deployable_lane_names};
use hmac::{Hmac, Mac};
use std::os::unix::fs::{symlink, PermissionsExt};

fn plan() -> Value {
    let mut data: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../deploy/verifier-lanes/profile.example.json"
    )))
    .unwrap();
    for row in data["lanes"].as_array_mut().unwrap() {
        row["revision"] = json!("a".repeat(40));
        row["manifest_sha256"] = json!("b".repeat(64));
    }
    data
}

fn workspace() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    profile::init(root.join("keys").to_str().unwrap()).unwrap();
    temp
}

fn render(root: &Path, p: &Value, name: &str) -> Result<()> {
    let path = root.join("plan");
    fs::write(&path, p.to_string()).unwrap();
    profile::render(
        path.to_str().unwrap(),
        root.join("keys").to_str().unwrap(),
        root.join(name).to_str().unwrap(),
    )
}

fn host(root: &Path) -> String {
    root.join("one/host").to_str().unwrap().to_owned()
}

#[test]
fn one_set_of_keys_split_across_three_roles_without_rotation() {
    let temp = workspace();
    let d = temp.path();
    let keys = d.join("keys");
    assert_eq!(
        fs::metadata(&keys).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(profile::init(keys.to_str().unwrap()).is_err());
    render(d, &plan(), "one").unwrap();
    assert!(render(d, &plan(), "one").is_err());
    render(d, &plan(), "two").unwrap();
    let mut secrets = BTreeSet::new();
    for lane in deployable_lane_names() {
        let q = load(&host(d), lane).unwrap();
        let read = |role: &str| {
            let file = format!("{role}/{}.env", slug(lane));
            let one = private_read(&d.join("one").join(&file)).unwrap();
            assert_eq!(one, private_read(&d.join("two").join(&file)).unwrap());
            String::from_utf8(one).unwrap()
        };
        let worker = read("worker");
        let server = read("queue");
        let token = worker
            .lines()
            .find_map(|s| s.strip_prefix("PM_VERIFY_WORKER_TOKEN="))
            .unwrap();
        assert!(server.contains(token) && server.contains(&q.submit) && server.contains(&q.key));
        assert!(!worker.contains(&q.submit) && !worker.contains(&q.key) && !q.text.contains(token));
        assert!(!q.text.contains("PM_VERIFY_DELIVERY_LANES"));
        assert_eq!(
            worker.contains("PM_VERIFY_BUILD_MODULES="),
            lane.starts_with("BUILD_")
        );
        assert_eq!(worker.contains("PM_VERIFY_TOOLKIT_BIN="), lane == "L2");
        for secret in [&q.submit, &q.key, token] {
            assert!(secrets.insert(secret.to_string()));
        }
    }
    assert_eq!(secrets.len(), 15);
}

#[test]
fn unsafe_or_incomplete_profiles_do_not_create_output() {
    let temp = workspace();
    for (path, value) in [
        ("/project_id", json!("..")),
        ("/lean_bin", json!("/tmp/../lean")),
        ("/environment", json!("a\nPM_DRAFT_URL=x")),
        ("/lanes/0/port", json!(8791)),
        ("/lanes/1/port", json!(8794)),
        ("/lanes/0/revision", json!("0".repeat(40))),
        ("/lanes/1/toolkit_bin", Value::Null),
        ("/lanes/1/toolkit_repo", json!("/repo\nOTHER=bad")),
        ("/lanes/1/timeout_secs", json!(601)),
        ("/lanes/2/modules", json!(["Mod", "Mod"])),
        ("/lanes/3/modules", json!(["../bad"])),
        ("/lanes/4/manifest_sha256", json!("x")),
        ("/lanes/4/memory_mb", json!(1)),
        ("/lanes/4/name", json!("L1")),
    ] {
        let mut p = plan();
        *p.pointer_mut(path).unwrap() = value;
        assert!(render(temp.path(), &p, "bad").is_err(), "{path}");
        assert!(!temp.path().join("bad").exists());
    }
    for url in [
        "http://remote:8080",
        "https://a.example/path",
        "https://a.example/?token=x",
        "http://127.0.0.1:8794",
        "https://a.example#fragment",
    ] {
        let mut p = plan();
        p["lanes"][1]["host_url"] = json!(url);
        assert!(render(temp.path(), &p, "bad").is_err(), "{url}");
    }
    let mut p = plan();
    p["lanes"][0]["host_url"] = json!("https://queue.example");
    p["lanes"].as_array_mut().unwrap().truncate(1);
    render(temp.path(), &p, "one").unwrap();
    assert_eq!(
        load(&host(temp.path()), "AXIOMS").unwrap().url,
        "https://queue.example"
    );
    assert!(load(&host(temp.path()), "L2").is_err());
}

#[test]
fn reject_private_file_aliases_injection_and_reused_keys() {
    let temp = workspace();
    let d = temp.path();
    render(d, &plan(), "one").unwrap();
    let path = d.join("one/host/l2.env");
    let clean = fs::read_to_string(&path).unwrap();
    for extra in [
        "OTHER=value\n",
        "PM_VERIFY_L2_PROJECT_ID=same\n",
        "PM_VERIFY_L2_PLANS=/tmp\n",
        "PM_VERIFY_L2_RECEIPT_KEY=x\r\n",
    ] {
        fs::write(&path, format!("{clean}{extra}")).unwrap();
        assert!(load(&host(d), "L2").is_err());
    }
    fs::write(&path, &clean).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(load(&host(d), "L2").is_err());
    fs::rename(&path, d.join("copy")).unwrap();
    symlink(d.join("copy"), &path).unwrap();
    assert!(load(&host(d), "L2").is_err());
    let mut keys: Value = serde_json::from_slice(&private_read(&d.join("keys")).unwrap()).unwrap();
    keys["L2"][0] = keys["AXIOMS"][2].clone();
    fs::write(d.join("keys"), keys.to_string()).unwrap();
    assert!(render(d, &plan(), "bad").is_err());
}

#[test]
fn check_real_bench_delivery_kinds_and_compare_and_swap() {
    let m: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../deploy/lean4-delivery.example.json"
    )))
    .unwrap();
    let old: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../crates/pm-host/tests/fixtures/bench-lean4.json"
    )))
    .unwrap();
    let prior =
        json!({"manifest":old,"manifest_version":old["version"],"revision":7,"enabled":true});
    let current = json!({"manifest":m,"manifest_version":m["version"],"revision":8,"enabled":true});
    assert_eq!(proposal(None, m.clone()).unwrap()["expected_revision"], 0);
    assert_eq!(
        proposal(Some(&prior), m.clone()).unwrap()["expected_revision"],
        7
    );
    let mut altered = m.clone();
    altered["display_name"] = json!("modified");
    assert!(proposal(Some(&current), altered).is_err());
    for name in deployable_lane_names() {
        eligible(&current, name).unwrap();
        assert!(eligible(&prior, name).is_err());
        let mut bad = current.clone();
        bad["enabled"] = json!(false);
        assert!(eligible(&bad, name).is_err());
        bad = current.clone();
        bad["manifest"]["delivery_kinds"][route(name).unwrap().1]["auto_accept_on_verify_pass"] =
            json!(true);
        assert!(eligible(&bad, name).is_err());
    }
}

#[test]
fn online_identity_and_kind_matter_even_when_busy() {
    let temp = workspace();
    let d = temp.path();
    render(d, &plan(), "one").unwrap();
    for name in deployable_lane_names() {
        let q = load(&host(d), name).unwrap();
        let w = json!({"worker_id":q.worker,"environment_id":q.environment,"trusted":true,
            "capability":route(name).unwrap().0,"effective_kinds":[name],"status":"ONLINE",
            "active_jobs":1,"max_concurrency":1});
        let stats = json!({"workers":[w],"online_workers":1,"total_slots":1,"busy_slots":1});
        matches_worker(&stats, name, &q).unwrap();
        for (key, v) in [
            ("worker_id", json!("other")),
            ("environment_id", json!("other")),
            ("capability", json!("lean4:l1")),
            ("trusted", json!(false)),
            ("effective_kinds", json!(["L1"])),
            ("status", json!("OFFLINE")),
            ("probe_pending", json!(true)),
            ("ready", json!(false)),
        ] {
            let mut wrong = stats.clone();
            wrong["workers"][0][key] = v;
            assert!(matches_worker(&wrong, name, &q).is_err(), "{key}");
        }
    }
}

#[test]
fn require_a_recent_signed_result_for_the_selected_environment() {
    let temp = workspace();
    render(temp.path(), &plan(), "one").unwrap();
    let dir = host(temp.path());
    let lane = "BUILD_L2";
    let mut q = load(&dir, lane).unwrap();
    let rid = format!("deploy-1000-{}", "b".repeat(64));
    let req = json!({"schema_version":1,"request_id":rid,"project_id":q.project,"bench_id":"lean4-proof",
        "manifest_version":"deploy-probe.1","work_id":rid,"delivery_id":rid,"work_version":1,
        "environment_id":q.environment,"capability":"lean4:module-build","content_sha256":"c".repeat(64)});
    let mut body = req.clone();
    for (k, v) in [
        ("worker_id", json!(q.worker)),
        ("lease_id", json!("lease-0000000000000001")),
        ("epoch", json!(1)),
        ("attempt", json!(1)),
        ("outcome", json!("passed")),
        ("trusted", json!(true)),
    ] {
        body[k] = v;
    }
    let payload = body.to_string();
    let mut mac = Hmac::<Sha256>::new_from_slice(q.key.as_bytes()).unwrap();
    mac.update(b"pm-verifier-v1\n");
    mac.update(payload.as_bytes());
    let view = json!({"request":req,"state":"completed","attempts":1,
         "signed":{"payload":payload,"mac":hex::encode(mac.finalize().into_bytes())}});
    let evidence = json!({"url":q.url,"request":req,"response":view});
    assert!(require_probe(&dir, lane, &q, 1100).is_err());
    save_probe(&dir, lane, evidence.clone()).unwrap();
    require_probe(&dir, lane, &q, 1100).unwrap();
    assert!(require_probe(&dir, lane, &q, 999).is_err());
    assert!(require_probe(&dir, lane, &q, 87401).is_err());
    let mut wrong = evidence.clone();
    wrong["response"]["signed"]["mac"] = json!("ff".repeat(32));
    save_probe(&dir, lane, wrong).unwrap();
    assert!(require_probe(&dir, lane, &q, 1100).is_err());
    save_probe(&dir, lane, evidence).unwrap();
    q.project = "other".into();
    assert!(require_probe(&dir, lane, &q, 1100).is_err());
    save_probe(&dir, lane, Value::Null).unwrap();
    assert!(require_probe(&dir, lane, &q, 1100).is_err());
}
