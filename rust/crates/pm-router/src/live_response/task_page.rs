//! Bounded pages of one already-authorized, scoped live snapshot.
//! Page numbers never become keys in the host's live caches.

use super::{LiveBody, LiveResponse};
use crate::ApiError;
use axum::body::Bytes;
use pm_domain::DomainError;
use serde::Deserialize;
use serde_json::{json, value::RawValue, Value};
use std::collections::{BTreeMap, HashSet};

#[derive(Debug)]
pub(crate) struct TaskPage {
    page: u32,
    limit: usize,
    status: Option<&'static str>,
}

const OTHER_STATUS: &str = "OTHER";

fn supported_status(status: &str) -> Option<&'static str> {
    const STATUSES: &[&str] = &[
        "ACTIVE",
        "PREFLIGHT_PASSED",
        "PREFLIGHT_FAILED",
        "MERGED",
        "MERGE_FAILED",
        "ARCHIVED",
        OTHER_STATUS,
    ];
    STATUSES.iter().copied().find(|&known| known == status)
}

impl TaskPage {
    pub(crate) fn parse(pairs: &[(String, String)]) -> Result<Option<Self>, ApiError> {
        if !pairs.iter().any(|(k, v)| k == "view" && v == "task_page") {
            return Ok(None);
        }
        let invalid = || ApiError::bad_request("invalid_live_task_page");
        let mut query = Self {
            page: 1,
            limit: 50,
            status: None,
        };
        let mut seen = HashSet::new();
        for (key, value) in pairs {
            if !seen.insert(key) {
                return Err(invalid());
            }
            match (key.as_str(), value.as_str()) {
                ("view", "task_page") | ("public", "0" | "1") | ("status", "ALL") => (),
                // The regular live handler validates the catalogue scope.
                ("topic" | "include_internal" | "include_archived", _) => (),
                ("page", raw) => query.page = raw.parse().map_err(|_| invalid())?,
                ("limit", raw) => query.limit = raw.parse().map_err(|_| invalid())?,
                ("status", raw) => query.status = Some(supported_status(raw).ok_or_else(invalid)?),
                _ => return Err(invalid()),
            }
        }
        if query.page == 0 || !(1..=100).contains(&query.limit) {
            return Err(invalid());
        }
        Ok(Some(query))
    }
}

#[derive(Debug)]
pub(super) struct TaskIndex<T = Bytes> {
    tasks_total: u64,
    maintenance: bool,
    rows: Vec<T>,
    by_status: BTreeMap<&'static str, Vec<usize>>,
}

fn invalid_snapshot(_: serde_json::Error) -> DomainError {
    DomainError::Internal("invalid live task snapshot".into())
}

impl TaskIndex {
    // Each row is a slice of the shared buffer. Decode only the status while
    // indexing, then materialize at most one page of rows on each request.
    fn build(bytes: &Bytes) -> Result<Self, DomainError> {
        #[derive(Deserialize)]
        struct Source<'a> {
            outcomes: Outcomes,
            #[serde(default)]
            maintenance: bool,
            #[serde(borrow)]
            tasks_summary: Vec<&'a RawValue>,
        }
        #[derive(Deserialize)]
        struct Outcomes {
            tasks_total: u64,
        }
        #[derive(Deserialize)]
        struct Status {
            status: String,
        }
        let source: Source<'_> = serde_json::from_slice(bytes).map_err(invalid_snapshot)?;
        let mut index = Self {
            tasks_total: source.outcomes.tasks_total,
            maintenance: source.maintenance,
            rows: Vec::with_capacity(source.tasks_summary.len()),
            by_status: BTreeMap::new(),
        };
        for row in source.tasks_summary {
            let status: Status = serde_json::from_str(row.get()).map_err(invalid_snapshot)?;
            index.push(&status.status, bytes.slice_ref(row.get().as_bytes()));
        }
        Ok(index)
    }
}

impl<T> TaskIndex<T> {
    fn push(&mut self, status: &str, row: T) {
        // Keep the original row, but group all unrecognised values (even a
        // literal "ALL") under one bounded key. Unknown query values still fail.
        self.by_status
            .entry(supported_status(status).unwrap_or(OTHER_STATUS))
            .or_default()
            .push(self.rows.len());
        self.rows.push(row);
    }

    fn page(
        &self,
        query: TaskPage,
        public: bool,
        decode: impl Fn(&T) -> Result<Value, DomainError>,
    ) -> Result<Value, DomainError> {
        let selected = query.status.map(|status| {
            self.by_status
                .get(status)
                .map(Vec::as_slice)
                .unwrap_or_default()
        });
        let total = selected.map_or(self.rows.len(), <[usize]>::len);
        let start = ((query.page - 1) as usize)
            .saturating_mul(query.limit)
            .min(total);
        let end = start.saturating_add(query.limit).min(total);
        let mut rows = Vec::with_capacity(end - start);
        for i in start..end {
            let mut row = decode(&self.rows[selected.map_or(i, |indices| indices[i])])?;
            if public {
                if let Some(object) = row.as_object_mut() {
                    object.remove("owner_planner");
                }
            }
            rows.push(row);
        }
        let mut counts = json!({"ALL": self.rows.len()});
        for (status, indices) in &self.by_status {
            counts[*status] = json!(indices.len());
        }
        let mut payload = json!({
            "maintenance": self.maintenance,
            "outcomes": { "tasks_total": self.tasks_total },
            "tasks_summary_filtered": true,
            "tasks_page": {
                "page": query.page, "limit": query.limit, "total": total,
                "status_counts": counts,
            },
        });
        payload["tasks_summary"] = Value::Array(rows);
        Ok(payload)
    }
}

impl LiveResponse {
    pub(crate) async fn task_page(
        self,
        query: TaskPage,
        public: bool,
    ) -> Result<Value, DomainError> {
        // Keep cold indexing and uncached snapshot processing off Tokio.
        tokio::task::spawn_blocking(move || match self.body {
            LiveBody::Fresh(value) => {
                // With TTL=0 there is no shared buffer. Borrow the existing
                // rows directly instead of serializing the full dashboard.
                let invalid = || DomainError::Internal("invalid live task snapshot".into());
                let rows = value["tasks_summary"].as_array().ok_or_else(invalid)?;
                let mut index = TaskIndex {
                    tasks_total: value["outcomes"]["tasks_total"]
                        .as_u64()
                        .ok_or_else(invalid)?,
                    maintenance: value["maintenance"].as_bool().unwrap_or_default(),
                    rows: Vec::with_capacity(rows.len()),
                    by_status: BTreeMap::new(),
                };
                for row in rows {
                    index.push(row["status"].as_str().ok_or_else(invalid)?, row);
                }
                index.page(query, public, |row| Ok((*row).clone()))
            }
            LiveBody::Shared { bytes, index } => index
                .get_or_init(|| TaskIndex::build(&bytes))
                .as_ref()
                .map_err(Clone::clone)?
                .page(query, public, |bytes| {
                    serde_json::from_slice(bytes).map_err(invalid_snapshot)
                }),
        })
        .await
        .map_err(|_| DomainError::Internal("live task page interrupted".into()))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pm_service::live::LiveSnapshot;

    #[tokio::test]
    async fn pages_reuse_the_current_snapshot_only_and_match_uncached_reads() {
        let rows = (0..512)
            .map(|i| {
                json!({
                    "task_id": format!("课题-{i}"),
                    "status": if i % 2 == 0 { "ALL" } else { "ACTIVE" },
                    "owner_planner": "Ada",
                    "module_name": "M".repeat(1024),
                })
            })
            .collect::<Vec<_>>();
        let source = LiveSnapshot {
            etag: "same".into(),
            payload: json!({ "maintenance": true, "outcomes": {"tasks_total": 1000}, "tasks_summary": rows }),
        };
        let shared = LiveResponse::shared(source.clone()).unwrap();
        let LiveBody::Shared { index, .. } = &shared.body else {
            unreachable!()
        };
        assert!(index.get().is_none());
        let page = || TaskPage {
            page: 2,
            limit: 3,
            status: Some("ACTIVE"),
        };
        let public = shared.clone().task_page(page(), true).await.unwrap();
        assert!(index.get().is_some());
        assert_eq!(public["tasks_summary"][0]["task_id"], "课题-7");
        assert_eq!(public["tasks_page"]["status_counts"]["ALL"], 512);
        assert_eq!(public["tasks_page"]["status_counts"]["OTHER"], 256);
        assert_eq!(public["tasks_page"]["total"], 256);
        assert_eq!(public["maintenance"], true);
        assert!(public["tasks_summary"][0].get("owner_planner").is_none());
        assert!(
            serde_json::to_vec(&public).unwrap().len() * 100 < shared.json_bytes().unwrap().len()
        );
        assert_eq!(
            LiveResponse::from(source)
                .task_page(page(), true)
                .await
                .unwrap(),
            public
        );
        let other = shared
            .clone()
            .task_page(
                TaskPage {
                    status: Some("OTHER"),
                    ..page()
                },
                true,
            )
            .await
            .unwrap();
        assert_eq!(other["tasks_page"]["total"], 256);
        assert_eq!(other["tasks_summary"][0]["task_id"], "课题-6");
        assert_eq!(other["tasks_summary"][0]["status"], "ALL");
        let private = shared.task_page(page(), false).await.unwrap();
        assert_eq!(private["tasks_summary"][0]["owner_planner"], "Ada");

        let empty = LiveResponse::shared(LiveSnapshot {
            etag: "same".into(),
            payload: json!({"outcomes": {"tasks_total": 1000}, "tasks_summary": []}),
        })
        .unwrap()
        .task_page(page(), true)
        .await
        .unwrap();
        assert_eq!(empty["tasks_summary"], json!([]));
        assert_eq!(empty["tasks_page"]["status_counts"], json!({"ALL": 0}));
    }
}
