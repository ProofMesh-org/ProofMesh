//! External verifier pool HTTP client and cache (#1426).
//! Pure cross-source merge logic lives in `client/merge.rs`; worker row
//! normalization lives once in `worker.rs`.

mod merge;

use super::{
    ExternalVerifierPoolClient, ExternalVerifierPoolConfig, ExternalVerifierPoolSnapshot,
    PoolSample,
};
use crate::live::import_evidence::{extract_worker_import_states, LivePoolImportEvidence};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const POOL_CACHE_TTL: Duration = Duration::from_secs(2);
const POOL_FETCH_TIMEOUT: Duration = Duration::from_millis(500);
pub(super) const MAX_POOL_RESPONSE_BYTES: usize = 1_048_576;

impl ExternalVerifierPoolClient {
    pub(crate) fn new(
        summary: Option<ExternalVerifierPoolConfig>,
        trusted: impl IntoIterator<Item = (String, String)>,
    ) -> Option<Self> {
        let trusted: Vec<_> = trusted.into_iter().collect();
        if summary.is_none() && trusted.is_empty() {
            return None;
        }
        let sources_total = trusted.len() + usize::from(summary.is_some());
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(POOL_FETCH_TIMEOUT)
            .build()
            .ok()?;
        let summary = summary.map(|config| {
            let base = config.url.trim_end_matches('/').to_string();
            let url = if base.ends_with("/internal/pool/summary") {
                base
            } else {
                format!("{base}/internal/pool/summary")
            };
            (url, config.token)
        });
        let trusted = trusted
            .into_iter()
            .map(|(url, token)| {
                let base = url.trim_end_matches('/').to_string();
                let stats_url = if base.ends_with("/v1/stats") {
                    base
                } else {
                    format!("{base}/v1/stats")
                };
                (stats_url, token)
            })
            .collect();
        Some(Self {
            http,
            summary,
            trusted,
            sources_total,
            cache: Mutex::default(),
            latest_import_snapshot: Arc::new(RwLock::new(None)),
        })
    }

    pub(crate) fn sources_total(&self) -> usize {
        self.sources_total
    }

    pub fn import_evidence(&self) -> LivePoolImportEvidence {
        LivePoolImportEvidence::new(Arc::clone(&self.latest_import_snapshot))
    }

    /// Refresh the cached external verifier pool telemetry and synchronously
    /// update the `LivePoolImportEvidence` snapshot (safe to call from
    /// background tasks without blocking request handlers).
    pub async fn refresh_import_evidence(&self) {
        let _ = self.fetch().await;
    }

    async fn fetch_one(
        http: &reqwest::Client,
        url: &str,
        token: Option<&str>,
    ) -> Option<merge::FetchedPoolReply> {
        let mut req = http.get(url);
        if let Some(tok) = token {
            req = req.bearer_auth(tok);
        }
        let mut resp = req.send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.ok()? {
            if bytes.len().saturating_add(chunk.len()) > MAX_POOL_RESPONSE_BYTES {
                return None;
            }
            bytes.extend_from_slice(&chunk);
        }
        let raw: Value = serde_json::from_slice(&bytes).ok()?;
        merge::FetchedPoolReply::from_json_value(raw)
    }

    pub(crate) async fn fetch(&self) -> Option<ExternalVerifierPoolSnapshot> {
        // A cache generation has one initializer, shared across dashboard,
        // direct pool and background requests. A cancelled read leaves the
        // cell available to a waiter. Never hold the generation lock over I/O.
        let cell = {
            let mut guard = self.cache.lock().await;
            if guard.get().is_some_and(|sample| {
                sample.snapshot.is_none() || sample.completed.elapsed() >= POOL_CACHE_TTL
            }) {
                *guard = Arc::default();
            }
            Arc::clone(&guard)
        };
        cell.get_or_init(|| async {
            let snapshot = self.read_upstreams().await;
            // A complete telemetry outage is unknown, not positive evidence
            // that the previous worker inventory is still available. Import
            // evidence is always extracted from `pool.workers` (first-row
            // configured priority), never from the capacity side view.
            let states = snapshot
                .as_ref()
                .map(|sample| extract_worker_import_states(&sample.workers));
            *self
                .latest_import_snapshot
                .write()
                .unwrap_or_else(|e| e.into_inner()) = states;
            PoolSample {
                completed: Instant::now(),
                snapshot,
            }
        })
        .await
        .snapshot
        .clone()
    }

    async fn read_upstreams(&self) -> Option<ExternalVerifierPoolSnapshot> {
        // Keep one timeout window for the draft pool and all trusted queues.
        // Preserve configured priority (trusted index order, then summary) when
        // duplicate workers are reported: first row wins verbatim.
        let mut reads = tokio::task::JoinSet::new();
        for (index, (url, token)) in self.trusted.iter().cloned().enumerate() {
            let http = self.http.clone();
            reads.spawn(async move {
                (
                    index,
                    true,
                    Self::fetch_one(&http, &url, Some(&token)).await,
                )
            });
        }
        if let Some((url, token)) = self.summary.clone() {
            let http = self.http.clone();
            reads.spawn(async move {
                (
                    usize::MAX,
                    false,
                    Self::fetch_one(&http, &url, token.as_deref()).await,
                )
            });
        }
        let mut replies = BTreeMap::new();
        while let Some(reply) = reads.join_next().await {
            if let Ok((index, trusted, Some(result))) = reply {
                replies.insert(index, (result, trusted));
            }
        }
        if replies.is_empty() {
            return None;
        }
        Some(merge::merge_replies(replies, self.sources_total))
    }
}
