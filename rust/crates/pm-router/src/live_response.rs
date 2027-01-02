//! A live response is either one caller's view or the encoded result of one
//! anonymous cache fill. A weak ETag intentionally ignores some fields, so
//! it cannot be used as a key for sharing response bytes across generations.
use axum::body::Bytes;
use pm_domain::DomainError;
use pm_service::live::LiveSnapshot;
use serde_json::Value;
use std::sync::{Arc, OnceLock};

mod task_page;
use task_page::TaskIndex;
pub(crate) use task_page::TaskPage;

#[derive(Debug, Clone)]
pub struct LiveResponse {
    pub etag: String,
    body: LiveBody,
}

#[derive(Debug, Clone)]
enum LiveBody {
    Fresh(Value),
    Shared {
        bytes: Bytes,
        index: Arc<OnceLock<Result<TaskIndex, DomainError>>>,
    },
}

impl From<LiveSnapshot> for LiveResponse {
    fn from(snapshot: LiveSnapshot) -> Self {
        Self {
            etag: snapshot.etag,
            body: LiveBody::Fresh(snapshot.payload),
        }
    }
}

impl LiveResponse {
    /// Called inside the host's existing async cache initializer, after
    /// projection and redaction. The JSON tree can then be dropped.
    pub fn shared(snapshot: LiveSnapshot) -> Result<Self, DomainError> {
        Ok(Self {
            etag: snapshot.etag,
            body: LiveBody::Shared {
                bytes: encode(&snapshot.payload)?,
                index: Arc::default(),
            },
        })
    }

    /// Uncached views serialize only after checking If-None-Match.
    pub fn json_bytes(&self) -> Result<Bytes, DomainError> {
        match &self.body {
            LiveBody::Fresh(payload) => encode(payload),
            LiveBody::Shared { bytes, .. } => Ok(bytes.clone()),
        }
    }
}

fn encode(payload: &Value) -> Result<Bytes, DomainError> {
    serde_json::to_vec(payload)
        .map(Bytes::from)
        .map_err(|_| DomainError::Internal("serialize_payload".into()))
}
