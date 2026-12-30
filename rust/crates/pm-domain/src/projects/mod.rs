//! Project-local collaboration. No bench controls identity, lease epochs or verdicts.

mod action;
mod manifest;

#[cfg(test)]
mod tests;

use crate::DomainError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectVisibility {
    #[default]
    Private,
    Public,
}

impl ProjectVisibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Public => "public",
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BenchManifest {
    pub schema_version: u32,
    pub bench_id: String,
    pub version: String,
    pub display_name: String,
    pub work_kinds: BTreeMap<String, Value>,
    pub delivery_kinds: BTreeMap<String, Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    /// Zero creates a binding. A toggle may omit the unchanged manifest.
    pub expected_revision: i64,
    pub enabled: bool,
    pub manifest: Option<BenchManifest>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub delivery_id: String,
    pub version: i64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewWork {
    pub work_id: String,
    pub bench_id: String,
    pub manifest_version: String,
    pub kind: String,
    pub title: String,
    pub spec: Value,
    pub source: Option<Source>,
    #[serde(default)]
    pub sources: Vec<Source>,
}

impl NewWork {
    /// Legacy `source` is the single-source shorthand; `sources` is used for
    /// decomposition fan-out or a merge over multiple accepted deliveries.
    pub fn effective_sources(&self) -> Vec<Source> {
        if let Some(source) = &self.source {
            vec![source.clone()]
        } else {
            self.sources.clone()
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Claim {
    pub work_version: i64,
    pub expected_epoch: i64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Submission {
    pub work_version: i64,
    pub lease_epoch: i64,
    pub request_id: String,
    pub kind: String,
    pub input_fingerprint: String,
    pub config_sha256: String,
    /// A declaration by the author, never an execution result.
    pub evidence_level: String,
    pub content: String,
}

#[derive(Debug, Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Accepted,
    NeedsRevision,
}

impl Decision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::NeedsRevision => "needs_revision",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub version: i64,
    pub decision: Decision,
    pub note: String,
}

pub const DEFAULT_DISPATCH_GUARD_TTL_SECS: u64 = 1800;
pub const MIN_DISPATCH_GUARD_TTL_SECS: u64 = 60;
pub const MAX_DISPATCH_GUARD_TTL_SECS: u64 = 86_400;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchGuard {
    pub guard_id: String,
    pub delivery_id: String,
    pub work_version: i64,
    pub lease_epoch: i64,
    pub manifest_version: String,
    pub bench_id: String,
    pub kind: String,
    pub content_sha256: String,
    #[serde(default)]
    pub evidence_level: Option<String>,
    #[serde(default)]
    pub ttl_secs: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SettlementEvent {
    pub event_id: String,
    pub source: String,
    pub member_id: String,
    #[serde(default)]
    pub subject: String,
    pub points: f64,
    #[serde(default)]
    pub ratio_snapshot: Option<f64>,
    #[serde(default)]
    pub reversal_of: Option<String>,
    pub idempotency_key: String,
    pub created_at: f64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewKnowledgeEntry {
    pub entry_id: String,
    pub kind: String,
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default = "empty_object")]
    pub metadata: Value,
}

fn empty_object() -> Value {
    Value::Object(Default::default())
}

/// Collection cursors are exclusive resource IDs in the requested scope.
/// They never grant membership or point to a stored server-side snapshot.
#[derive(Debug)]
pub struct ProjectPage {
    limit: u16,
    after: Option<String>,
}

impl ProjectPage {
    pub fn new(limit: u16, after: Option<String>) -> Result<Self, DomainError> {
        if !(1..=50).contains(&limit) || after.as_deref().is_some_and(|key| !id(key)) {
            return Err(DomainError::BadRequest("invalid_project_query".into()));
        }
        Ok(Self { limit, after })
    }

    pub fn limit(&self) -> u16 {
        self.limit
    }

    pub fn after(&self) -> Option<&str> {
        self.after.as_deref()
    }
}

/// A transport chooses the operation. All actor information comes from the Host.
#[derive(Debug)]
pub enum ProjectAction {
    Create {
        title: String,
        members: Vec<String>,
        visibility: ProjectVisibility,
    },
    Inspect,
    Bind(String, Binding),
    CreateWork(NewWork),
    ListWork {
        page: ProjectPage,
        claimable_only: bool,
    },
    Work(String),
    Claim(String, Claim),
    Submit(String, Submission),
    ListDeliveries {
        page: ProjectPage,
        pending_only: bool,
    },
    Delivery(String),
    Review(String, Review),
    DispatchGuard(String, DispatchGuard),
    ReleaseDispatchGuard(String, String),
    ForceReleaseDispatchGuard {
        work_id: String,
        guard_id: Option<String>,
        reason: String,
    },
    ListKnowledge {
        page: ProjectPage,
        kind: Option<String>,
        tag: Option<String>,
        query: Option<String>,
    },
    Knowledge(String),
    RecordKnowledge(NewKnowledgeEntry),
    Roster,
    RecordSettlement(SettlementEvent),
}

/// Canonical ProofMesh protocol identifier (`C-038`):
/// `1..=128` ASCII bytes, leading `[A-Za-z0-9]`, rest `[A-Za-z0-9_.:-]`, no `".."`.
pub fn is_valid_protocol_identifier(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=128).contains(&b.len())
        && b[0].is_ascii_alphanumeric()
        && !s.contains("..")
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || b"-_:.".contains(c))
}

fn id(s: &str) -> bool {
    is_valid_protocol_identifier(s)
}

// PostgreSQL jsonb cannot represent a zero code point.
fn json_ok(v: &Value) -> bool {
    match v {
        Value::String(s) => !s.contains('\0'),
        Value::Array(a) => a.iter().all(json_ok),
        Value::Object(o) => o.iter().all(|(k, v)| !k.contains('\0') && json_ok(v)),
        _ => true,
    }
}
