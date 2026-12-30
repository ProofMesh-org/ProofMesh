use super::{
    profile::{digest, module, origin, plain, private_read, random, route, slug, write_new},
    Result,
};
use pm_domain::projects::BenchManifest;
use pm_service::verifier::{
    client::{is_valid_verifier_identifier as id, verify_signed_status},
    TrustedJobStatus, VerifierRequestEnvelope,
};
use reqwest::blocking::{Client, RequestBuilder};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::Path,
    time::{Duration, Instant},
};

const BENCH: &str = "lean4-proof";

fn client() -> Result<Client> {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| "cannot construct HTTP client")
}

fn request(builder: RequestBuilder) -> Result<Value> {
    let r = builder.send().map_err(|_| "cannot reach endpoint")?;
    if !r.status().is_success() {
        return Err("endpoint rejected request");
    }
    let mut buf = Vec::new();
    r.take(1_048_577)
        .read_to_end(&mut buf)
        .map_err(|_| "cannot read endpoint response")?;
    if buf.len() > 1_048_576 {
        return Err("oversized response");
    }
    serde_json::from_slice(&buf).map_err(|_| "expected JSON response")
}

fn manifest(v: Value) -> Result<BenchManifest> {
    let m: BenchManifest = serde_json::from_value(v).map_err(|_| "invalid Lean manifest")?;
    m.validate_for(BENCH).map_err(|_| "invalid Lean manifest")?;
    Ok(m)
}

fn current(c: &Client, host: &str, project: &str) -> Result<Option<Value>> {
    if !id(project) {
        return Err("invalid project");
    }
    let mut get = c.get(format!("{}/api/v4/projects/{project}", origin(host)?));
    if let Ok(token) = std::env::var("PM_DEPLOY_PROJECT_READ_TOKEN") {
        get = get.bearer_auth(token);
    }
    let view = request(get)?;
    if view["project_id"] != project {
        return Err("wrong project");
    }
    let benches = view["benches"].as_array().ok_or("missing benches")?;
    let mut rows = benches.iter().filter(|b| b["bench_id"] == BENCH);
    let row = rows.next().cloned();
    if rows.next().is_some() {
        return Err("ambiguous Lean binding");
    }
    Ok(row)
}

fn proposal(previous: Option<&Value>, candidate: Value) -> Result<Value> {
    let m = manifest(candidate.clone())?;
    let revision = if let Some(row) = previous {
        if row["manifest_version"] == m.version && row["manifest"] != candidate {
            return Err("choose a new version for changed manifest contents");
        }
        row["revision"]
            .as_i64()
            .filter(|n| *n > 0)
            .ok_or("invalid current revision")?
    } else {
        0
    };
    Ok(json!({"expected_revision":revision,"enabled":true,"manifest":candidate}))
}

pub(super) fn binding(host: &str, project: &str, path: &str) -> Result<()> {
    let file = fs::read(path).map_err(|_| "cannot read manifest")?;
    let candidate = serde_json::from_slice(&file).map_err(|_| "invalid manifest file")?;
    let row = current(&client()?, host, project)?;
    println!("{}", proposal(row.as_ref(), candidate)?);
    Ok(())
}

fn eligible(row: &Value, lane: &str) -> Result<()> {
    let (cap, kind) = route(lane)?;
    let m = manifest(row["manifest"].clone())?;
    let work = if lane.starts_with("BUILD_") {
        "module"
    } else {
        "theorem_node"
    };
    let delivery = m
        .delivery_kinds
        .get(kind)
        .ok_or("missing delivery kind in bound manifest")?;
    if row["enabled"] != true
        || row["manifest_version"] != m.version
        || !m.work_kinds.contains_key(work)
        || delivery["auto_verify_capability"] != cap
        || delivery["auto_accept_on_verify_pass"] != false
    {
        return Err("enable matching Lean manifest with manual review");
    }
    Ok(())
}

struct Queue {
    project: String,
    url: String,
    environment: String,
    worker: String,
    submit: String,
    key: String,
    // Only the six validated, scoped entries can reach systemd.
    text: String,
}

fn load(dir: &str, lane: &str) -> Result<Queue> {
    route(lane)?;
    let bytes = private_read(&Path::new(dir).join(format!("{}.env", slug(lane))))?;
    let text = String::from_utf8(bytes).map_err(|_| "invalid host env encoding")?;
    let prefix = format!("PM_VERIFY_{lane}_");
    let mut env = BTreeMap::new();
    for line in text.split_terminator('\n') {
        let (k, v) = line
            .strip_prefix(&prefix)
            .and_then(|s| s.split_once('='))
            .ok_or("wrong lane or role")?;
        if !plain(v) || env.insert(k, v).is_some() {
            return Err("unsafe or duplicate env entry");
        }
    }
    let mut take = |k: &str| {
        env.remove(k)
            .map(str::to_owned)
            .ok_or("missing host env entry")
    };
    let project = take("PROJECT_ID")?;
    let environment = take("ENVIRONMENT")?;
    let worker = take("WORKER_ID")?;
    let url = origin(&take("URL")?)?;
    let submit = take("SUBMIT_TOKEN")?;
    let key = take("RECEIPT_KEY")?;
    if !env.is_empty()
        || !id(&project)
        || !id(&worker)
        || !id(&environment)
        || !environment.ends_with(&format!(":{}", slug(lane)))
        || !digest(&submit, 64)
        || !digest(&key, 64)
        || submit == key
        || !text.ends_with('\n')
    {
        return Err("invalid Host lane binding");
    }
    Ok(Queue {
        project,
        url,
        environment,
        worker,
        submit,
        key,
        text,
    })
}

fn matches_worker(stats: &Value, lane: &str, q: &Queue) -> Result<()> {
    let (cap, _) = route(lane)?;
    let rows = stats["workers"].as_array().ok_or("missing workers")?;
    let [w] = rows.as_slice() else {
        return Err("expected one dedicated worker");
    };
    if stats["online_workers"] != 1
        || stats["total_slots"] != 1
        || w["worker_id"] != q.worker
        || w["status"] != "ONLINE"
        || w["trusted"] != true
        || w["capability"] != cap
        || w["environment_id"] != q.environment
        || w["effective_kinds"] != json!([lane])
        || w["probe_pending"] == true
        || w["ready"] == false
    {
        return Err("trusted worker offline or mismatched lane, environment or identity");
    }
    Ok(())
}

fn stats(c: &Client, lane: &str, q: &Queue) -> Result<()> {
    let view = request(c.get(format!("{}/v1/stats", q.url)).bearer_auth(&q.submit))?;
    matches_worker(&view, lane, q)
}

pub(super) fn select(dir: &str, lanes: &str, host: &str, out: Option<&str>) -> Result<()> {
    let c = client()?;
    let mut env = format!("PM_VERIFY_DELIVERY_LANES={lanes}\n");
    let mut seen = BTreeSet::new();
    let mut projects = BTreeMap::new();
    for lane in lanes.split(',') {
        let q = load(dir, lane)?;
        for field in [&q.url, &q.worker, &q.submit, &q.key] {
            if !seen.insert(field.clone()) {
                return Err("duplicate lane, worker, endpoint or secret");
            }
        }
        eprintln!("Checking {lane}");
        if !projects.contains_key(&q.project) {
            projects.insert(
                q.project.clone(),
                current(&c, host, &q.project)?.ok_or("no Lean binding")?,
            );
        }
        eligible(&projects[&q.project], lane)?;
        stats(&c, lane, &q)?;
        if out.is_some() {
            require_probe(dir, lane, &q, now()?)?;
        }
        env.push_str(&q.text);
    }
    if let Some(path) = out {
        write_new(Path::new(path), env.as_bytes())?;
    }
    Ok(())
}

fn now() -> Result<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|t| t.as_secs())
        .map_err(|_| "invalid clock")
}

// Keep the public request and signed response, never the source or secrets.
// Time is part of the signed request ID. A recent ONLINE heartbeat alone
// does not show whether the actual compiler or its dependencies work.
fn save_probe(dir: &str, lane: &str, data: Value) -> Result<()> {
    use std::io::Write;
    let mut file =
        tempfile::NamedTempFile::new_in(dir).map_err(|_| "probe directory is not writable")?;
    file.write_all(data.to_string().as_bytes())
        .map_err(|_| "cannot stage probe result")?;
    file.persist(Path::new(dir).join(format!("{}.probe.json", slug(lane))))
        .map_err(|_| "cannot store probe result")?;
    Ok(())
}

fn pass(q: &Queue, req: &VerifierRequestEnvelope, view: &Value) -> Result<bool> {
    match verify_signed_status(view, req, &[&q.key], &q.worker)
        .map_err(|_| "invalid probe receipt or binding")?
    {
        TrustedJobStatus::Pending { .. } => Ok(false),
        TrustedJobStatus::Completed {
            outcome,
            trusted: true,
            verified: false,
            ..
        } if outcome == "passed" => Ok(true),
        TrustedJobStatus::Completed {
            failure_class: Some(class),
            ..
        } if class == "environment" => Err("probe failed in the worker environment"),
        TrustedJobStatus::Exhausted | TrustedJobStatus::ExhaustedWithDetails { .. } => {
            Err("probe exhausted retries")
        }
        _ => Err("probe did not produce a trusted pass"),
    }
}

fn require_probe(dir: &str, lane: &str, q: &Queue, ts: u64) -> Result<()> {
    const REPROBE: &str = "run a fresh signed probe for this lane before selecting it";
    let bytes = private_read(&Path::new(dir).join(format!("{}.probe.json", slug(lane))))
        .map_err(|_| REPROBE)?;
    let data: Value = serde_json::from_slice(&bytes).map_err(|_| REPROBE)?;
    let r: VerifierRequestEnvelope =
        serde_json::from_value(data["request"].clone()).map_err(|_| REPROBE)?;
    let (when, nonce) = r
        .request_id
        .strip_prefix("deploy-")
        .and_then(|s| s.split_once('-'))
        .ok_or(REPROBE)?;
    let age = ts
        .checked_sub(when.parse::<u64>().map_err(|_| REPROBE)?)
        .ok_or(REPROBE)?;
    if age > 86400
        || !digest(nonce, 64)
        || r.schema_version != 1
        || r.bench_id != BENCH
        || r.project_id != q.project
        || r.environment_id != q.environment
        || r.capability != route(lane)?.0
        || r.manifest_version != "deploy-probe.1"
        || r.work_version != 1
        || r.request_id != r.work_id
        || r.request_id != r.delivery_id
        || data["url"] != q.url
        || !pass(q, &r, &data["response"])?
    {
        return Err(REPROBE);
    }
    Ok(())
}

// An explicit diagnostic write to the dedicated queue only. Never dispatch
// project deliveries, read the PM database, or treat evidence as acceptance.
pub(super) fn probe(dir: &str, lane: &str, build: Option<(&str, &str)>) -> Result<()> {
    let c = client()?;
    let q = load(dir, lane)?;
    let (cap, _) = route(lane)?;
    let (target, source, signatures) = match (lane.starts_with("BUILD_"), build) {
        (true, Some((name, path))) if module(name) => {
            let input = fs::read_to_string(path).map_err(|_| "cannot read approved module")?;
            if input.is_empty() || input.len() > 1_048_576 {
                return Err("invalid module size");
            }
            (name, input, Vec::new())
        }
        (false, None) => {
            let target = "Conjectures.Demo.Probe";
            let signature = format!("theorem {target} : True");
            (
                target,
                format!("{signature} := by trivial\n"),
                vec![signature],
            )
        }
        _ => return Err("only builds require a module name and its exact approved source file"),
    };
    save_probe(dir, lane, Value::Null)?;
    stats(&c, lane, &q)?;
    let rid = format!("deploy-{}-{}", now()?, random()?);
    let req = VerifierRequestEnvelope {
        schema_version: 1,
        request_id: rid.clone(),
        project_id: q.project.clone(),
        bench_id: BENCH.into(),
        manifest_version: "deploy-probe.1".into(),
        work_id: rid.clone(),
        work_version: 1,
        delivery_id: rid.clone(),
        capability: cap.into(),
        environment_id: q.environment.clone(),
        content_sha256: hex::encode(Sha256::digest(source.as_bytes())),
    };
    let post = |op: &str, body: Value| {
        request(
            c.post(format!("{}/v1/{op}", q.url))
                .bearer_auth(&q.submit)
                .json(&body),
        )
    };
    let reply = post(
        "enqueue-lean",
        json!({"request":req,"source":source,"signatures":signatures,
        "allowed_imports":[],"target_module":target}),
    )?;
    if reply["request_id"] != rid || reply["status"] != "enqueued" {
        return Err("invalid probe acknowledgement");
    }
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(660) {
        let view = post("status", json!({"request_id":rid}))?;
        if pass(&q, &req, &view)? {
            save_probe(
                dir,
                lane,
                json!({"request":req,"url":q.url,"response":view}),
            )?;
            println!("{lane} signed probe passed");
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    Err("probe timed out, check the queue before retrying")
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
