use pm_domain::{MultiMergePendingTask, MultiMergeSettleResponse, SignedMultiMergeReceipt};
use serde::Deserialize;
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

#[derive(Deserialize)]
struct PendingListResp {
    tasks: Vec<MultiMergePendingTask>,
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

    pub fn list_pending_tasks(&self) -> Result<Vec<MultiMergePendingTask>, String> {
        let url = format!("{}/internal/multi-merge/tasks", self.base_url);
        let resp = self
            .client
            .get(&url)
            .bearer_auth(&self.token)
            .send()
            .map_err(|e| format!("GET {url}: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(format!("GET {url} returned {status}: {body}"));
        }
        let parsed: PendingListResp = resp
            .json()
            .map_err(|e| format!("decode pending tasks: {e}"))?;
        Ok(parsed.tasks)
    }

    /// Streams NDJSON directly from Host to `dest_path` on disk in O(1) RAM.
    pub fn download_export_ndjson(
        &self,
        task_id: &str,
        merge_version: Option<i32>,
        dest_path: &Path,
    ) -> Result<u64, String> {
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
            .map_err(|e| format!("GET {url}: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(format!("GET {url} returned {status}: {body}"));
        }
        let file =
            File::create(dest_path).map_err(|e| format!("create {}: {e}", dest_path.display()))?;
        let mut writer = BufWriter::with_capacity(256 * 1024, file);
        let copied = io::copy(&mut resp, &mut writer)
            .map_err(|e| format!("stream export to {}: {e}", dest_path.display()))?;
        writer
            .flush()
            .map_err(|e| format!("flush {}: {e}", dest_path.display()))?;
        Ok(copied)
    }

    pub fn settle_task(
        &self,
        task_id: &str,
        signed: &SignedMultiMergeReceipt,
    ) -> Result<MultiMergeSettleResponse, String> {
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
            .map_err(|e| format!("POST {url}: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(format!("POST {url} returned {status}: {body}"));
        }
        resp.json()
            .map_err(|e| format!("decode settle response: {e}"))
    }
}
