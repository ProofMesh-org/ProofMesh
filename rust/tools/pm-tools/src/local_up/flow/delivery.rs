use super::AcceptedDelivery;
use crate::local_up::http::call;
use crate::local_up::util::sha256_hex;
use crate::local_up::{require, Failure, Result, EXIT_API};
use reqwest::{Client, Method};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) async fn deliver_and_review(
    client: &Client,
    base: &str,
    tokens: &BTreeMap<String, String>,
    project: &str,
    lease: Value,
    summary: &mut Value,
) -> Result<AcceptedDelivery> {
    // 5. Deliver as Author; the same request must replay the same receipt.
    let content = "Local quickstart sample report.\nRows: [1, 1, 2]; distinct values: 2.\n";
    let content_sha256 = sha256_hex(content);
    let config_sha256 = sha256_hex("local-quickstart-config v1\n");
    let submit = json!({
        "work_version": lease["work_version"],
        "lease_epoch": lease["lease_epoch"],
        "request_id": "local-r1",
        "kind": "sample_report",
        "input_fingerprint": format!("sha256:{config_sha256}"),
        "config_sha256": config_sha256,
        "evidence_level": "observation",
        "content": content
    });
    let receipt = call(
        client,
        base,
        tokens,
        "Author",
        Method::POST,
        &format!("/{project}/work/probe/deliveries"),
        Some(&submit),
        200,
    )
    .await?;
    require(
        receipt.get("author_id").and_then(Value::as_str) == Some("Author"),
        format!("作者应为 Author：{receipt}"),
    )?;
    require(
        receipt.get("content_sha256").and_then(Value::as_str) == Some(content_sha256.as_str()),
        format!("content_sha256 不符：{receipt}"),
    )?;
    require(
        receipt.get("version").and_then(Value::as_i64) == Some(1),
        format!("交付版本应为 1：{receipt}"),
    )?;
    let delivery_id = receipt
        .get("delivery_id")
        .and_then(Value::as_str)
        .ok_or_else(|| Failure::new(EXIT_API, format!("回执缺少 delivery_id：{receipt}")))?
        .to_string();
    let version = receipt
        .get("version")
        .and_then(Value::as_i64)
        .ok_or_else(|| Failure::new(EXIT_API, format!("回执缺少 version：{receipt}")))?;

    let replay = call(
        client,
        base,
        tokens,
        "Author",
        Method::POST,
        &format!("/{project}/work/probe/deliveries"),
        Some(&submit),
        200,
    )
    .await?;
    require(
        replay == receipt,
        format!("同请求重放应返回同一回执：{replay}"),
    )?;
    summary["checks"]["delivery_replay_identical"] = json!(true);
    eprintln!("[5/9] Author 提交交付 {delivery_id} v{version}，重放回执一致");

    // 6. Self-review is forbidden; read back before review.
    let accept =
        json!({"version": version, "decision": "accepted", "note": "Local quickstart accepted"});
    let self_denied = call(
        client,
        base,
        tokens,
        "Author",
        Method::POST,
        &format!("/{project}/deliveries/{delivery_id}/review"),
        Some(&accept),
        403,
    )
    .await?;
    require(
        self_denied.get("error").and_then(Value::as_str) == Some("self_review_forbidden"),
        format!("自审应被拒绝：{self_denied}"),
    )?;
    summary["checks"]["self_review_forbidden"] = json!(true);
    let pending = call(
        client,
        base,
        tokens,
        "Ada",
        Method::GET,
        &format!("/{project}/deliveries/{delivery_id}"),
        None,
        200,
    )
    .await?;
    require(
        pending.get("review_status").and_then(Value::as_str) == Some("pending"),
        format!("复核前应为 pending：{pending}"),
    )?;
    require(
        pending.get("version").and_then(Value::as_i64) == Some(version),
        format!("交付版本不符：{pending}"),
    )?;
    require(
        pending.get("content").and_then(Value::as_str) == Some(content),
        "交付正文回读不一致",
    )?;
    eprintln!("[6/9] 自审被拒绝；Ada 读回交付正文，状态 pending");

    // 7. Non-author review by Plan.
    let accepted = call(
        client,
        base,
        tokens,
        "Plan",
        Method::POST,
        &format!("/{project}/deliveries/{delivery_id}/review"),
        Some(&accept),
        200,
    )
    .await?;
    require(
        accepted.get("review_status").and_then(Value::as_str) == Some("accepted"),
        format!("复核应为 accepted：{accepted}"),
    )?;
    require(
        accepted.get("reviewer_id").and_then(Value::as_str) == Some("Plan"),
        format!("复核者应为 Plan：{accepted}"),
    )?;
    eprintln!("[7/9] 非作者成员 Plan 复核通过（accepted）");

    Ok(AcceptedDelivery {
        delivery_id,
        version,
        content,
        content_sha256,
        config_sha256,
        receipt,
        accept,
    })
}
