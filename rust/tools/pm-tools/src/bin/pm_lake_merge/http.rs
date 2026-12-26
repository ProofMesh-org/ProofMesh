use super::runner::{HostError, HostErrorKind, MultiMergeHostApi};
use pm_domain::{MultiMergePendingTask, MultiMergeSettleResponse, SignedMultiMergeReceipt};
use serde::Deserialize;
use std::fmt;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::time::Duration;

#[derive(Clone)]
pub struct HostClient {
    base_url: String,
    token: String,
    client: reqwest::blocking::Client,
}

impl fmt::Debug for HostClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostClient")
            .field("base_url", &self.base_url)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

#[derive(Deserialize)]
struct PendingListResp {
    tasks: Vec<MultiMergePendingTask>,
}

fn classify_http_status(status: reqwest::StatusCode) -> HostErrorKind {
    if status == reqwest::StatusCode::CONFLICT {
        HostErrorKind::Conflict
    } else if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        HostErrorKind::Transient
    } else {
        HostErrorKind::ClientError
    }
}

impl HostClient {
    pub fn new(base_url: &str, token: String) -> Result<Self, String> {
        let base_url = base_url.trim_end_matches('/').to_owned();
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(600))
            .build()
            .map_err(|e| format!("build http client: {e}"))?;
        Ok(Self {
            base_url,
            token,
            client,
        })
    }
}

impl MultiMergeHostApi for HostClient {
    fn list_pending_tasks(&self) -> Result<Vec<MultiMergePendingTask>, HostError> {
        let url = format!("{}/internal/multi-merge/tasks", self.base_url);
        let resp = self
            .client
            .get(&url)
            .bearer_auth(&self.token)
            .send()
            .map_err(|e| HostError::new(HostErrorKind::Transient, format!("GET {url}: {e}")))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(HostError::new(
                classify_http_status(status),
                format!("GET {url} returned {status}: {body}"),
            ));
        }
        let parsed: PendingListResp = resp.json().map_err(|e| {
            HostError::new(
                HostErrorKind::Transient,
                format!("decode pending tasks: {e}"),
            )
        })?;
        Ok(parsed.tasks)
    }

    /// Streams NDJSON directly from Host to `dest_path` on disk in O(1) RAM.
    fn download_export_ndjson(
        &self,
        task_id: &str,
        merge_version: Option<i32>,
        dest_path: &Path,
    ) -> Result<u64, HostError> {
        let mut url = format!(
            "{}/internal/multi-merge/tasks/{task_id}/export",
            self.base_url
        );
        if let Some(v) = merge_version {
            url.push_str(&format!("?merge_version={v}"));
        }
        let mut resp = self
            .client
            .get(&url)
            .bearer_auth(&self.token)
            .send()
            .map_err(|e| HostError::new(HostErrorKind::Transient, format!("GET {url}: {e}")))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(HostError::new(
                classify_http_status(status),
                format!("GET {url} returned {status}: {body}"),
            ));
        }
        let file = File::create(dest_path).map_err(|e| {
            HostError::new(
                HostErrorKind::Transient,
                format!("create {}: {e}", dest_path.display()),
            )
        })?;
        let mut writer = BufWriter::with_capacity(256 * 1024, file);
        let copied = io::copy(&mut resp, &mut writer).map_err(|e| {
            HostError::new(
                HostErrorKind::Transient,
                format!("stream export to {}: {e}", dest_path.display()),
            )
        })?;
        writer.flush().map_err(|e| {
            HostError::new(
                HostErrorKind::Transient,
                format!("flush {}: {e}", dest_path.display()),
            )
        })?;
        Ok(copied)
    }

    fn settle_task(
        &self,
        task_id: &str,
        signed: &SignedMultiMergeReceipt,
    ) -> Result<MultiMergeSettleResponse, HostError> {
        let url = format!(
            "{}/internal/multi-merge/tasks/{task_id}/settle",
            self.base_url
        );
        let resp = self
            .client
            .post(&url)
            .bearer_auth(&self.token)
            .json(signed)
            .send()
            .map_err(|e| HostError::new(HostErrorKind::Transient, format!("POST {url}: {e}")))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(HostError::new(
                classify_http_status(status),
                format!("POST {url} returned {status}: {body}"),
            ));
        }
        resp.json().map_err(|e| {
            HostError::new(
                HostErrorKind::Transient,
                format!("decode settle response: {e}"),
            )
        })
    }
}
