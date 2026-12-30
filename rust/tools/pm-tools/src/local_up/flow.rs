mod delivery;
mod followup;
mod project;

use super::{Failure, Options, Result, EXIT_PREREQ, MANIFEST_VERSION};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) fn demo_manifest(bench: &str) -> Value {
    json!({
        "schema_version": 1,
        "bench_id": bench,
        "display_name": "Local synthetic workbench",
        "version": MANIFEST_VERSION,
        "work_kinds": {
            "sample_task": {"label": "sample_task"},
            "followup_task": {"label": "followup_task"}
        },
        "delivery_kinds": {
            "sample_report": {"auto_accept_on_verify_pass": false}
        }
    })
}

pub(super) fn validate_demo_manifest(bench: &str) -> Result<()> {
    let manifest: pm_domain::projects::BenchManifest = serde_json::from_value(demo_manifest(bench))
        .map_err(|error| Failure::new(EXIT_PREREQ, format!("内置合成清单解析失败：{error}")))?;
    manifest
        .validate_for(bench)
        .map_err(|reason| Failure::new(EXIT_PREREQ, format!("内置合成清单未通过校验：{reason}")))
}

struct AcceptedDelivery {
    delivery_id: String,
    version: i64,
    content: &'static str,
    content_sha256: String,
    config_sha256: String,
    receipt: Value,
    accept: Value,
}

pub(super) async fn run_demo(
    client: &Client,
    base: &str,
    tokens: &BTreeMap<String, String>,
    opts: &Options,
    summary: &mut Value,
) -> Result<()> {
    let lease = project::create_and_claim(client, base, tokens, opts, summary).await?;
    let accepted =
        delivery::deliver_and_review(client, base, tokens, &opts.project, lease, summary).await?;
    followup::reference_and_read_back(client, base, tokens, opts, accepted, summary).await
}
