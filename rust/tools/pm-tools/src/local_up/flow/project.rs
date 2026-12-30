use super::demo_manifest;
use crate::local_up::http::call;
use crate::local_up::{require, Options, Result, MANIFEST_VERSION};
use reqwest::{Client, Method};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) async fn create_and_claim(
    client: &Client,
    base: &str,
    tokens: &BTreeMap<String, String>,
    opts: &Options,
    summary: &mut Value,
) -> Result<Value> {
    let project = opts.project.as_str();
    let bench = opts.bench.as_str();
    let manifest = demo_manifest(bench);

    // 1. A host credential without a named member must not act as a project member.
    let denied = call(
        client,
        base,
        tokens,
        "Host",
        Method::POST,
        "",
        Some(&json!({"project_id": project, "title": "Local ProofMesh demo"})),
        403,
    )
    .await?;
    require(
        denied.get("error").and_then(Value::as_str) == Some("named_member_required"),
        format!("Host 凭据应被拒绝：{denied}"),
    )?;
    summary["checks"]["host_token_requires_named_member"] = json!(true);
    eprintln!("[1/9] 身份校验：Host 凭据被拒绝（named_member_required）");

    // 2. Create the project as Plan; members are fixed at creation.
    let created = call(
        client,
        base,
        tokens,
        "Plan",
        Method::POST,
        "",
        Some(&json!({
            "project_id": project,
            "title": "Local ProofMesh demo",
            "members": ["Author", "Ada"],
            "visibility": "private"
        })),
        200,
    )
    .await?;
    require(
        created.get("owner_id").and_then(Value::as_str) == Some("Plan"),
        format!("创建者应成为 owner：{created}"),
    )?;
    require(
        created.get("visibility").and_then(Value::as_str) == Some("private"),
        format!("visibility 应为 private：{created}"),
    )?;
    summary["project"] = created.clone();
    eprintln!("[2/9] 项目 {project} 已创建，owner=Plan，成员=Author,Ada（visibility=private）");

    // 3. Bind the synthetic manifest.
    let bound = call(
        client,
        base,
        tokens,
        "Plan",
        Method::PUT,
        &format!("/{project}/benches/{bench}"),
        Some(&json!({"expected_revision": 0, "enabled": true, "manifest": manifest})),
        200,
    )
    .await?;
    require(
        bound.get("revision").and_then(Value::as_i64) == Some(1),
        format!("首次绑定 revision 应为 1：{bound}"),
    )?;
    require(
        bound.get("manifest_version").and_then(Value::as_str) == Some(MANIFEST_VERSION),
        format!("绑定版本不符：{bound}"),
    )?;
    summary["binding"] = json!({
        "bench_id": bench,
        "revision": bound.get("revision"),
        "manifest_version": bound.get("manifest_version"),
        "enabled": true
    });
    eprintln!("[3/9] 已绑定清单 {bench}@{MANIFEST_VERSION}，revision=1");

    // 4. Create work and claim it as Author.
    call(
        client,
        base,
        tokens,
        "Plan",
        Method::POST,
        &format!("/{project}/work"),
        Some(&json!({
            "work_id": "probe",
            "bench_id": bench,
            "manifest_version": MANIFEST_VERSION,
            "kind": "sample_task",
            "title": "Local synthetic sample",
            "spec": {"rows": [1, 1, 2]}
        })),
        200,
    )
    .await?;
    let lease = call(
        client,
        base,
        tokens,
        "Author",
        Method::POST,
        &format!("/{project}/work/probe/claim"),
        Some(&json!({"work_version": 1, "expected_epoch": 0})),
        200,
    )
    .await?;
    require(
        lease.get("holder_id").and_then(Value::as_str) == Some("Author"),
        format!("租约持有者应为 Author：{lease}"),
    )?;
    require(
        lease.get("lease_epoch").and_then(Value::as_i64) == Some(1),
        format!("lease_epoch 应为 1：{lease}"),
    )?;
    eprintln!(
        "[4/9] 工作 probe 创建，Author 认领成功（lease_epoch={}）",
        lease
            .get("lease_epoch")
            .and_then(Value::as_i64)
            .unwrap_or(-1)
    );
    Ok(lease)
}
