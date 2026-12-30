//! Cryptographic receipt signing/verification and service wiring for
//! multi-file Lean 4 Lake whole-task merges.

mod receipt;

pub use receipt::{
    canonical_multi_merge_payload, sign_multi_merge_receipt, verify_multi_merge_receipt,
};

use crate::metrics::{ImportProfile, LeanImportMetrics};
use crate::verifier::assembly::multi_file::{
    render_audit_module, render_contract_module, render_node_module_with_profile,
    render_root_module, render_shared_module, validate_and_order_topology,
    MultiFileManifestBuilder, MultiFileTaskPlan,
};
use pm_data::{DataError, MultiMergeRepository};
use pm_domain::{
    DomainError, MultiMergeExportFrame, MultiMergePendingTask, MultiMergeSettleResponse,
    SignedMultiMergeReceipt, StoredMergedManifest, MERGE_MODE_MULTI_FILE,
};
use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;
use tokio::sync::mpsc;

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
}

// Keep the settlement events on the original multi_merge tracing target.
include!("multi_merge/settlement.rs");

#[cfg(test)]
mod tests;
