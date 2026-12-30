//! Cryptographic receipt signing/verification and service wiring for
//! multi-file Lean 4 Lake whole-task merges.

use crate::metrics::{ImportProfile, LeanImportMetrics};
use crate::verifier::assembly::multi_file::{
    render_audit_module, render_contract_module, render_node_module_with_profile,
    render_root_module, render_shared_module, validate_and_order_topology,
    MultiFileManifestBuilder, MultiFileTaskPlan,
};
use hmac::{Hmac, Mac};
use pm_data::{DataError, MultiMergeRepository};
use pm_domain::{
    are_standard_lean_axioms, DomainError, MultiMergeExportFrame, MultiMergePendingTask,
    MultiMergeReceiptPayload, MultiMergeSettleResponse, SignedMultiMergeReceipt,
    StoredMergedManifest, MERGE_MODE_MULTI_FILE, MULTI_MERGE_SIGNING_DOMAIN,
};
use serde_json::Value;
use sha2::Sha256;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;
use tokio::sync::mpsc;

type HmacSha256 = Hmac<Sha256>;

/// Host configuration for the `/internal/multi-merge/*` endpoints.
#[derive(Clone, PartialEq, Eq)]
pub struct MultiMergeConfig {
    pub auth_token: String,
    pub receipt_key: String,
    pub fallback_receipt_keys: Vec<String>,
}

impl fmt::Debug for MultiMergeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MultiMergeConfig")
            .field("auth_token", &"[REDACTED]")
            .field("receipt_key", &"[REDACTED]")
            .field(
                "fallback_receipt_keys_count",
                &self.fallback_receipt_keys.len(),
            )
            .finish()
    }
}

fn canonicalize_value(v: Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut sorted = BTreeMap::new();
            for (k, val) in map {
                sorted.insert(k, canonicalize_value(val));
            }
            let mut out = serde_json::Map::with_capacity(sorted.len());
            for (k, val) in sorted {
                out.insert(k, val);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(canonicalize_value).collect()),
        other => other,
    }
}

/// Encodes `payload` as canonical sorted-key compact JSON.
pub fn canonical_multi_merge_payload(
    payload: &MultiMergeReceiptPayload,
) -> Result<String, DomainError> {
    let val = serde_json::to_value(payload)
        .map_err(|e| DomainError::Internal(format!("serialize multi-merge receipt: {e}")))?;
    serde_json::to_string(&canonicalize_value(val))
        .map_err(|e| DomainError::Internal(format!("encode canonical multi-merge receipt: {e}")))
}

fn compute_mac_hex(key: &str, canonical_payload: &str) -> Result<String, DomainError> {
    let mut mac = HmacSha256::new_from_slice(key.as_bytes())
        .map_err(|e| DomainError::Internal(format!("init multi-merge HMAC: {e}")))?;
    mac.update(MULTI_MERGE_SIGNING_DOMAIN);
    mac.update(canonical_payload.as_bytes());
    Ok(hex::encode(mac.finalize().into_bytes()))
}

/// Signs a multi-file merge receipt with `PM_MULTI_MERGE_RECEIPT_KEY`.
pub fn sign_multi_merge_receipt(
    payload: &MultiMergeReceiptPayload,
    key: &str,
) -> Result<SignedMultiMergeReceipt, DomainError> {
    let canonical = canonical_multi_merge_payload(payload)?;
    let mac = compute_mac_hex(key, &canonical)?;
    Ok(SignedMultiMergeReceipt {
        payload: canonical,
        mac,
    })
}

/// Verifies HMAC-SHA256 signature (supporting key rotation fallbacks), strict
/// canonical JSON encoding, schema version, outcome/failure tuple, and standard
/// axiom subset for `passed` receipts.
pub fn verify_multi_merge_receipt(
    signed: &SignedMultiMergeReceipt,
    primary_key: &str,
    fallback_keys: &[String],
) -> Result<MultiMergeReceiptPayload, DomainError> {
    let mac_bytes = hex::decode(signed.mac.trim())
        .map_err(|_| DomainError::Unauthorized("invalid multi-merge receipt mac hex".into()))?;
    if mac_bytes.len() != 32 {
        return Err(DomainError::Unauthorized(
            "invalid multi-merge receipt mac length".into(),
        ));
    }

    let mut verified = false;
    for key in std::iter::once(primary_key).chain(fallback_keys.iter().map(String::as_str)) {
        let mut mac = HmacSha256::new_from_slice(key.as_bytes())
            .map_err(|e| DomainError::Internal(format!("init multi-merge HMAC: {e}")))?;
        mac.update(MULTI_MERGE_SIGNING_DOMAIN);
        mac.update(signed.payload.as_bytes());
        if mac.verify_slice(&mac_bytes).is_ok() {
            verified = true;
            break;
        }
    }
    if !verified {
        return Err(DomainError::Unauthorized(
            "multi-merge receipt HMAC verification failed".into(),
        ));
    }

    let payload: MultiMergeReceiptPayload = serde_json::from_str(&signed.payload).map_err(|e| {
        DomainError::BadRequest(format!("invalid multi-merge receipt payload: {e}"))
    })?;
    let expected_canonical = canonical_multi_merge_payload(&payload)?;
    if signed.payload != expected_canonical {
        return Err(DomainError::BadRequest(
            "multi-merge receipt payload is not canonical JSON".into(),
        ));
    }

    validate_receipt_semantics(&payload)?;
    Ok(payload)
}

fn validate_receipt_semantics(p: &MultiMergeReceiptPayload) -> Result<(), DomainError> {
    if p.schema_version != 1 {
        return Err(DomainError::BadRequest(format!(
            "unsupported multi-merge receipt schema_version {}",
            p.schema_version
        )));
    }
    if p.merge_version <= 0 {
        return Err(DomainError::BadRequest(
            "multi-merge receipt merge_version must be positive".into(),
        ));
    }
    if !is_lower_sha256(&p.frozen_statement_sha256) || !is_lower_sha256(&p.manifest_sha256) {
        return Err(DomainError::BadRequest(
            "multi-merge receipt hashes must be 64-char lowercase hex".into(),
        ));
    }
    if !crate::verifier::client::is_valid_verifier_identifier(&p.worker_id) {
        return Err(DomainError::BadRequest(
            "multi-merge receipt has invalid worker_id".into(),
        ));
    }
    if p.toolchain.trim().is_empty() || p.toolchain.len() > 128 {
        return Err(DomainError::BadRequest(
            "multi-merge receipt has invalid toolchain".into(),
        ));
    }
    match (p.outcome.as_str(), p.failure_class.as_deref()) {
        ("passed", None) => {
            if !are_standard_lean_axioms(&p.axioms) {
                return Err(DomainError::BadRequest(format!(
                    "passed multi-merge receipt contains non-standard axioms: {:?}",
                    p.axioms
                )));
            }
        }
        ("failed", Some("proof_rejected")) => {}
        ("infra_fault", Some("timeout" | "resource_limit" | "environment")) => {}
        _ => {
            return Err(DomainError::BadRequest(format!(
                "invalid multi-merge receipt outcome/failure_class tuple: ({:?}, {:?})",
                p.outcome, p.failure_class
            )));
        }
    }
    Ok(())
}

fn is_lower_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Service orchestrating `/internal/multi-merge/*` endpoints in O(1) memory.
#[derive(Clone)]
pub struct MultiMergeService {
    repo: Arc<dyn MultiMergeRepository>,
    config: MultiMergeConfig,
    import_metrics: Arc<LeanImportMetrics>,
}

impl MultiMergeService {
    pub fn new(repo: Arc<dyn MultiMergeRepository>, config: MultiMergeConfig) -> Self {
        Self {
            repo,
            config,
            import_metrics: Arc::default(),
        }
    }

    pub fn with_import_metrics(mut self, metrics: Arc<LeanImportMetrics>) -> Self {
        self.import_metrics = metrics;
        self
    }

    pub fn auth_token(&self) -> &str {
        &self.config.auth_token
    }

    pub async fn list_pending_tasks(&self) -> Result<Vec<MultiMergePendingTask>, DomainError> {
        self.repo
            .list_pending_multi_merge_tasks()
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn export_task_stream(
        &self,
        task_id: &str,
        expected_merge_version: Option<i32>,
    ) -> Result<mpsc::Receiver<Result<MultiMergeExportFrame, DomainError>>, DomainError> {
        let mut raw = self
            .repo
            .stream_multi_merge_export(task_id, expected_merge_version)
            .await
            .map_err(DataError::into_domain)?;
        let (tx, rx) = mpsc::channel(8);
        tokio::spawn(async move {
            while let Some(item) = raw.recv().await {
                if tx.send(item.map_err(DataError::into_domain)).await.is_err() {
                    break;
                }
            }
        });
        Ok(rx)
    }

    pub async fn settle_task(
        &self,
        task_id: &str,
        signed: SignedMultiMergeReceipt,
    ) -> Result<MultiMergeSettleResponse, DomainError> {
        let receipt = verify_multi_merge_receipt(
            &signed,
            &self.config.receipt_key,
            &self.config.fallback_receipt_keys,
        )?;
        if receipt.task_id != task_id {
            return Err(DomainError::BadRequest(format!(
                "multi-merge receipt task_id {:?} does not match path {:?}",
                receipt.task_id, task_id
            )));
        }

        let snap = self
            .repo
            .load_multi_merge_topology(task_id)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::NotFound(format!("task {task_id} not found")))?;

        if snap.merge_mode != MERGE_MODE_MULTI_FILE {
            return Err(DomainError::Conflict(format!(
                "task {task_id} is in merge_mode {:?}, not multi_file",
                snap.merge_mode
            )));
        }
        if !matches!(snap.status.as_str(), "ACTIVE" | "MERGED") {
            return Ok(MultiMergeSettleResponse {
                ok: true,
                applied: false,
                task_id: task_id.to_owned(),
                merge_version: snap.header.merge_version,
                status: snap.status,
                manifest_sha256: receipt.manifest_sha256,
            });
        }
        if snap.header.merge_version != receipt.merge_version {
            return Err(DomainError::Conflict(format!(
                "stale multi-merge receipt: task merge_version is {}, receipt has {}",
                snap.header.merge_version, receipt.merge_version
            )));
        }
        if snap.header.module_name != receipt.module_name {
            return Err(DomainError::Conflict(
                "multi-merge receipt module_name does not match task".into(),
            ));
        }

        let plan = MultiFileTaskPlan::from_header(&snap.header)?;
        if plan.frozen_statement_sha256 != receipt.frozen_statement_sha256 {
            return Err(DomainError::Conflict(
                "multi-merge receipt frozen_statement_sha256 does not match task".into(),
            ));
        }

        let validated = validate_and_order_topology(&snap.nodes, &snap.header.frozen_statement)?;
        let root_node_id = snap
            .nodes
            .iter()
            .find(|n| n.root)
            .map(|n| n.id.clone())
            .ok_or_else(|| DomainError::BadRequest("missing root node".into()))?;

        if receipt.outcome == "infra_fault" {
            tracing::warn!(
                task_id = %task_id,
                merge_version = receipt.merge_version,
                worker_id = %receipt.worker_id,
                failure_class = ?receipt.failure_class,
                "multi-file Lake merge reported infra_fault; task remains ACTIVE for retry"
            );
            return Ok(MultiMergeSettleResponse {
                ok: true,
                applied: false,
                task_id: task_id.to_owned(),
                merge_version: receipt.merge_version,
                status: snap.status,
                manifest_sha256: receipt.manifest_sha256,
            });
        }

        // Recompute canonical manifest_sha256 by streaming every node row-by-row
        // from PG in O(1) memory so tampered or stale receipts can never settle.
        let mut rx = self
            .repo
            .stream_multi_merge_export(task_id, Some(receipt.merge_version))
            .await
            .map_err(DataError::into_domain)?;

        let mut builder = MultiFileManifestBuilder::new(plan.clone());
        if let Some(shared) = render_shared_module(&plan)? {
            builder.push_auxiliary(&shared);
        }
        let contract_file = render_contract_module(&plan)?;
        builder.push_auxiliary(&contract_file);
        let root_file = render_root_module(&plan, validated.root_seq, &validated.root_statement)?;
        builder.push_auxiliary(&root_file);
        let audit_file = render_audit_module(&plan)?;
        builder.push_auxiliary(&audit_file);

        // The Host rebuilds modules at settlement. Keep only fixed-size counts
        // until the manifest matches and the database accepts the transition.
        let mut profiles = [0; ImportProfile::ALL.len()];
        let mut saw_header = false;
        let mut seen_seqs = BTreeSet::new();
        while let Some(frame_res) = rx.recv().await {
            match frame_res.map_err(DataError::into_domain)? {
                MultiMergeExportFrame::Header(stream_header) => {
                    if stream_header != snap.header {
                        return Err(DomainError::Conflict(
                            "task metadata changed during multi-merge manifest verification".into(),
                        ));
                    }
                    saw_header = true;
                }
                MultiMergeExportFrame::Node(node) => {
                    if !seen_seqs.insert(node.seq) {
                        return Err(DomainError::Conflict(format!(
                            "duplicate node seq {} during streaming verification",
                            node.seq
                        )));
                    }
                    let (rendered, profile) =
                        render_node_module_with_profile(&plan, &node, &validated.seq_by_id)?;
                    profiles[profile as usize] += 1;
                    builder.push_node(&node.id, node.seq, &rendered);
                }
            }
        }
        if !saw_header || seen_seqs.len() != snap.nodes.len() {
            return Err(DomainError::Conflict(
                "task node set changed during multi-merge manifest verification".into(),
            ));
        }

        let computed = builder.finish();
        if computed.manifest_sha256 != receipt.manifest_sha256
            || computed.node_count != receipt.node_count
            || computed.total_source_bytes != receipt.total_source_bytes
        {
            return Err(DomainError::Conflict(format!(
                "multi-merge receipt manifest mismatch (expected sha={} nodes={} bytes={}, got sha={} nodes={} bytes={})",
                computed.manifest_sha256,
                computed.node_count,
                computed.total_source_bytes,
                receipt.manifest_sha256,
                receipt.node_count,
                receipt.total_source_bytes
            )));
        }

        let (target_status, applied) = if receipt.outcome == "passed" {
            let stored = StoredMergedManifest {
                format_version: computed.format_version,
                merge_mode: MERGE_MODE_MULTI_FILE.to_owned(),
                task_id: task_id.to_owned(),
                merge_version: receipt.merge_version,
                module_name: receipt.module_name.clone(),
                frozen_statement_sha256: receipt.frozen_statement_sha256.clone(),
                manifest_sha256: computed.manifest_sha256.clone(),
                node_count: computed.node_count,
                total_source_bytes: computed.total_source_bytes,
                axioms: receipt.axioms.clone(),
                toolchain: receipt.toolchain.clone(),
                baseline_manifest_sha256: receipt.baseline_manifest_sha256.clone(),
                worker_id: receipt.worker_id.clone(),
                elapsed_ms: receipt.elapsed_ms,
                artifact_uri: receipt.artifact_uri.clone(),
                receipt: signed,
            };
            let stored_json = serde_json::to_string(&stored)
                .map_err(|e| DomainError::Internal(format!("serialize merged_manifest: {e}")))?;
            let applied = self
                .repo
                .finish_multi_file_merge(
                    task_id,
                    receipt.merge_version,
                    &root_node_id,
                    &snap.header.frozen_statement,
                    &snap.header.module_name,
                    Ok((
                        &stored_json,
                        &computed.manifest_sha256,
                        &receipt.worker_id,
                        receipt.elapsed_ms,
                    )),
                )
                .await
                .map_err(DataError::into_domain)?;
            ("PREFLIGHT_PASSED", applied)
        } else {
            let detail = receipt
                .detail
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(2000).collect::<String>());
            let err_msg = match detail {
                Some(d) => format!("trusted multi-file Lake merge rejected the proof: {d}"),
                None => "trusted multi-file Lake merge rejected the proof".to_owned(),
            };
            let applied = self
                .repo
                .finish_multi_file_merge(
                    task_id,
                    receipt.merge_version,
                    &root_node_id,
                    &snap.header.frozen_statement,
                    &snap.header.module_name,
                    Err(&err_msg),
                )
                .await
                .map_err(DataError::into_domain)?;
            ("MERGE_FAILED", applied)
        };

        if applied {
            self.import_metrics.record_multi_file(profiles);
        }

        tracing::info!(
            task_id = %task_id,
            merge_version = receipt.merge_version,
            worker_id = %receipt.worker_id,
            manifest_sha256 = %computed.manifest_sha256,
            applied,
            target_status,
            "multi-file Lake merge settled"
        );
        Ok(MultiMergeSettleResponse {
            ok: true,
            applied,
            task_id: task_id.to_owned(),
            merge_version: receipt.merge_version,
            status: if applied {
                target_status.to_owned()
            } else {
                snap.status
            },
            manifest_sha256: computed.manifest_sha256,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_payload() -> MultiMergeReceiptPayload {
        MultiMergeReceiptPayload {
            schema_version: 1,
            task_id: "L-erdos-p1186".into(),
            merge_version: 2,
            module_name: "Conjectures.Erdos.P1186".into(),
            frozen_statement_sha256: "a".repeat(64),
            manifest_sha256: "b".repeat(64),
            node_count: 31,
            total_source_bytes: 2_100_000,
            outcome: "passed".into(),
            failure_class: None,
            axioms: vec!["Classical.choice".into(), "propext".into()],
            toolchain: "leanprover/lean4:v4.36.0".into(),
            baseline_manifest_sha256: "c".repeat(64),
            worker_id: "xupt-lake-merge-01".into(),
            elapsed_ms: 42_500,
            detail: None,
            artifact_uri: None,
        }
    }

    #[test]
    fn receipt_sign_verify_and_tamper_rejection() {
        let key = "0123456789abcdef0123456789abcdef";
        let old_key = "fedcba9876543210fedcba9876543210";
        let payload = sample_payload();

        let signed = sign_multi_merge_receipt(&payload, key).unwrap();
        assert_eq!(
            verify_multi_merge_receipt(&signed, key, &[]).unwrap(),
            payload
        );

        // Fallback rotation key works.
        let rotated = sign_multi_merge_receipt(&payload, old_key).unwrap();
        assert_eq!(
            verify_multi_merge_receipt(&rotated, key, &[old_key.to_owned()]).unwrap(),
            payload
        );

        // Tampered payload rejected.
        let mut tampered = signed.clone();
        tampered.payload = tampered.payload.replace("31", "32");
        assert!(verify_multi_merge_receipt(&tampered, key, &[]).is_err());

        // Non-standard axiom rejected even if validly signed!
        let mut bad_ax = sample_payload();
        bad_ax.axioms.push("sorryAx".into());
        let signed_bad = sign_multi_merge_receipt(&bad_ax, key).unwrap();
        assert!(verify_multi_merge_receipt(&signed_bad, key, &[]).is_err());
    }
}
