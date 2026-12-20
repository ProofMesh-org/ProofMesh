//! Project-local collaboration. No bench controls identity, lease epochs or verdicts.
use crate::{validate_member_id, DomainError};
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

#[derive(Debug, Deserialize, Serialize)]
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
}

fn id(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && !matches!(s, "." | "..")
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_:.".contains(&c))
}

fn text(s: &str, max: usize) -> bool {
    !s.trim().is_empty() && s.len() <= max && !s.contains('\0')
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

impl BenchManifest {
    fn valid_for(&self, bench: &str) -> bool {
        self.schema_version == 1
            && self.bench_id == bench
            && id(&self.version)
            && text(&self.display_name, 256)
            && [&self.work_kinds, &self.delivery_kinds]
                .iter()
                .all(|kinds| {
                    (1..=64).contains(&kinds.len())
                        && kinds
                            .iter()
                            .all(|(name, meta)| id(name) && meta.is_object() && json_ok(meta))
                })
            && self.delivery_kinds.values().all(|kind| {
                kind.get("auto_accept_on_verify_pass")
                    .is_none_or(|v| v == false)
            })
    }
}

impl ProjectAction {
    pub fn is_read(&self) -> bool {
        matches!(
            self,
            Self::Inspect
                | Self::ListWork { .. }
                | Self::Work(_)
                | Self::ListDeliveries { .. }
                | Self::Delivery(_)
        )
    }

    pub fn validate(&self, project: &str) -> Result<(), DomainError> {
        let valid = id(project)
            && match self {
                Self::Create { title, members, .. } => {
                    text(title, 256)
                        && members.len() <= 128
                        && members
                            .iter()
                            .all(|m| validate_member_id(m).is_ok_and(|valid| valid == *m))
                }
                Self::Inspect | Self::ListWork { .. } | Self::ListDeliveries { .. } => true,
                Self::Bind(bench, b) => {
                    id(bench)
                        && b.expected_revision >= 0
                        && b.manifest
                            .as_ref()
                            .map_or(b.expected_revision > 0, |m| m.valid_for(bench))
                }
                Self::CreateWork(w) => {
                    id(&w.work_id)
                        && id(&w.bench_id)
                        && id(&w.manifest_version)
                        && id(&w.kind)
                        && text(&w.title, 512)
                        && w.spec.is_object()
                        && json_ok(&w.spec)
                        && w.source
                            .as_ref()
                            .is_none_or(|s| id(&s.delivery_id) && s.version > 0)
                }
                Self::Work(key) | Self::Delivery(key) => id(key),
                Self::Claim(work, c) => id(work) && c.work_version > 0 && c.expected_epoch >= 0,
                Self::Submit(work, s) => {
                    id(work)
                        && s.work_version > 0
                        && s.lease_epoch > 0
                        && id(&s.request_id)
                        && id(&s.kind)
                        && id(&s.evidence_level)
                        && text(&s.input_fingerprint, 256)
                        && text(&s.content, 64 * 1024)
                        && s.config_sha256.len() == 64
                        && s.config_sha256
                            .bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                }
                Self::Review(key, r) => id(key) && r.version > 0 && text(&r.note, 4096),
            };
        valid
            .then_some(())
            .ok_or_else(|| DomainError::BadRequest("invalid_project_request".into()))
    }
}
