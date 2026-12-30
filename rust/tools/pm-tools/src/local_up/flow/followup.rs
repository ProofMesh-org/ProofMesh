use super::AcceptedDelivery;
use crate::local_up::http::call;
use crate::local_up::{require, Options, Result, MANIFEST_VERSION};
use reqwest::{Client, Method};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) async fn reference_and_read_back(
    client: &Client,
    base: &str,
    tokens: &BTreeMap<String, String>,
    opts: &Options,
    accepted: AcceptedDelivery,
    summary: &mut Value,
) -> Result<()> {
    let project = opts.project.as_str();
    let bench = opts.bench.as_str();
    let AcceptedDelivery {
        delivery_id,
        version,
        content,
        content_sha256,
        config_sha256,
        receipt,
        accept,
    } = accepted;

    // 8. Reference the accepted delivery from a new work item.
    let followup = json!({
        "work_id": "followup",
        "bench_id": bench,
        "manifest_version": MANIFEST_VERSION,
        "kind": "followup_task",
        "title": "Follow-up from the accepted report",
        "spec": {"rows": [1, 1, 2]},
        "source": {"delivery_id": delivery_id, "version": version}
    });
    let linked = call(
        client,
        base,
        tokens,
        "Plan",
        Method::POST,
        &format!("/{project}/work"),
        Some(&followup),
        200,
    )
    .await?;
    summary["reference_creation"] = linked;
    eprintln!("[8/9] Plan 引用已接受交付创建 followup 工作");

    // 9. Read back through Ada.
    let work = call(
        client,
        base,
        tokens,
        "Ada",
        Method::GET,
        &format!("/{project}/work/followup"),
        None,
        200,
    )
    .await?;
    require(
        work.get("status").and_then(Value::as_str) == Some("OPEN"),
        format!("followup 应为 OPEN：{:?}", work.get("status")),
    )?;
    require(
        work.get("verification_status").and_then(Value::as_str) == Some("unverified"),
        format!(
            "followup 应为 unverified：{:?}",
            work.get("verification_status")
        ),
    )?;
    let source = work.get("source").cloned().unwrap_or(Value::Null);
    require(
        source.get("project_id").and_then(Value::as_str) == Some(project),
        format!("source.project_id 不符：{source}"),
    )?;
    require(
        source.get("work_id").and_then(Value::as_str) == Some("probe"),
        format!("source.work_id 不符：{source}"),
    )?;
    require(
        source.get("delivery_id").and_then(Value::as_str) == Some(delivery_id.as_str()),
        format!("source.delivery_id 不符：{source}"),
    )?;
    require(
        source.get("version").and_then(Value::as_i64) == Some(version),
        format!("source.version 不符：{source}"),
    )?;
    require(
        source.get("content_sha256").and_then(Value::as_str) == Some(content_sha256.as_str()),
        "source.content_sha256 不符",
    )?;
    require(
        source.get("evidence_level").and_then(Value::as_str) == Some("observation"),
        "source.evidence_level 不符",
    )?;
    require(
        source.get("verification_status").and_then(Value::as_str) == Some("unverified"),
        "source.verification_status 应为 unverified",
    )?;
    require(
        source.get("review_status").and_then(Value::as_str) == Some("accepted"),
        "source.review_status 应为 accepted",
    )?;
    require(
        source.get("reviewer_id").and_then(Value::as_str) == Some("Plan"),
        "source.reviewer_id 应为 Plan",
    )?;

    let delivery = call(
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
        delivery.get("content").and_then(Value::as_str) == Some(content),
        "源交付正文回查不一致",
    )?;
    require(
        delivery.get("review_status").and_then(Value::as_str) == Some("accepted"),
        "源交付复核状态应为 accepted",
    )?;
    require(
        delivery.get("review_note").and_then(Value::as_str) == accept["note"].as_str(),
        "源交付复核说明不一致",
    )?;
    require(
        delivery.get("verification_status").and_then(Value::as_str) == Some("unverified"),
        "源交付应为 unverified",
    )?;
    require(
        delivery.get("evidence_level").and_then(Value::as_str) == Some("observation"),
        "源交付 evidence_level 不符",
    )?;
    require(
        delivery.get("reviewer_id").and_then(Value::as_str) == Some("Plan"),
        "源交付 reviewer_id 应为 Plan",
    )?;

    let probe = call(
        client,
        base,
        tokens,
        "Ada",
        Method::GET,
        &format!("/{project}/work/probe"),
        None,
        200,
    )
    .await?;
    require(
        probe.get("status").and_then(Value::as_str) == Some("ACCEPTED"),
        format!("probe 应为 ACCEPTED：{:?}", probe.get("status")),
    )?;
    let events: Vec<&str> = probe
        .get("events")
        .and_then(Value::as_array)
        .map(|events| {
            events
                .iter()
                .filter_map(|event| event.get("event_kind").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    let expected_events = [
        "work.created",
        "work.claimed",
        "delivery.submitted",
        "delivery.accepted",
    ];
    require(
        events == expected_events,
        format!("probe 事件序列不符：{events:?}"),
    )?;
    let claimable = call(
        client,
        base,
        tokens,
        "Ada",
        Method::GET,
        &format!("/{project}/work?claimable=true"),
        None,
        200,
    )
    .await?;
    let claimable_items = claimable
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut claimable_ids: Vec<&str> = claimable_items
        .iter()
        .filter_map(|item| item.get("work_id").and_then(Value::as_str))
        .collect();
    claimable_ids.sort_unstable();
    require(
        claimable_ids == ["followup"],
        format!("可认领列表应只含 followup：{claimable_ids:?}"),
    )?;
    let listed = &claimable_items[0];
    require(
        listed.get("source_delivery_id").and_then(Value::as_str) == Some(delivery_id.as_str()),
        format!("可认领列表的 source_delivery_id 不符：{listed}"),
    )?;
    require(
        listed.get("source_version").and_then(Value::as_i64) == Some(version),
        format!("可认领列表的 source_version 不符：{listed}"),
    )?;
    eprintln!("[9/9] Ada 回查通过：followup OPEN/unverified、源交付正文与复核说明一致、事件链完整");

    let config_sha256_for_summary = config_sha256.clone();
    summary["work"] = json!({
        "work_id": "probe",
        "status": probe.get("status"),
        "events": events,
        "verification_status": probe.get("verification_status")
    });
    summary["delivery"] = json!({
        "delivery_id": delivery_id,
        "version": version,
        "author_id": receipt.get("author_id"),
        "content_sha256": receipt.get("content_sha256"),
        "config_sha256": config_sha256_for_summary,
        "evidence_level": delivery.get("evidence_level"),
        "review_status": delivery.get("review_status"),
        "reviewer_id": delivery.get("reviewer_id"),
        "review_note": delivery.get("review_note"),
        "verification_status": delivery.get("verification_status")
    });
    summary["followup"] = json!({
        "work_id": "followup",
        "kind": "followup_task",
        "status": work.get("status"),
        "verification_status": work.get("verification_status"),
        "source": source,
        "claimable": claimable_ids
    });
    Ok(())
}
