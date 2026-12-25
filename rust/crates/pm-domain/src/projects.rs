//! Project-local collaboration. No bench controls identity, lease epochs or verdicts.
use crate::{validate_member_id, DomainError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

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

fn sha256(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        })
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
    /// Validate this manifest for a binding to research bench `bench`.
    ///
    /// The kind tables keep room for optional metadata so older minimal
    /// manifests (`{}` descriptors) remain bindable. Known fields are
    /// validated strictly, including the optional delivery-kind extension
    /// `capabilities` (the allowed set is `auto_verify_capability` plus
    /// `capabilities`).
    pub fn validate_for(&self, bench: &str) -> Result<(), String> {
        if self.schema_version != 1 {
            return Err(format!(
                "schema_version must be 1, got {}",
                self.schema_version
            ));
        }
        if !id(&self.bench_id) {
            return Err(format!(
                "invalid bench_id {:?}: must be 1..=128 ASCII id chars (not \".\" or \"..\")",
                self.bench_id
            ));
        }
        if self.bench_id != bench {
            return Err(format!(
                "bench_id {:?} does not match binding {bench:?}",
                self.bench_id
            ));
        }
        if matches!(self.version.as_str(), "" | "." | "..") {
            return Err(format!("invalid version {:?}", self.version));
        }
        if zero_version(&self.version) {
            return Err(format!("version {:?} must not be zero", self.version));
        }
        if !id(&self.version) {
            return Err(format!("invalid version {:?}", self.version));
        }
        if !label_ok(&self.display_name) {
            return Err(
                "display_name: must be 1..=128 non-control characters and not blank".into(),
            );
        }
        for (field, kinds) in [
            ("work_kinds", &self.work_kinds),
            ("delivery_kinds", &self.delivery_kinds),
        ] {
            if !(1..=64).contains(&kinds.len()) {
                return Err(format!("{field} must contain 1..=64 entries"));
            }
            for (name, meta) in kinds {
                if !id(name) {
                    return Err(format!("{field}: invalid kind identifier {name:?}"));
                }
                if !meta.is_object() {
                    return Err(format!("{field}.{name} must be an object"));
                }
                if !json_ok(meta) {
                    return Err(format!("{field}.{name} contains a NUL character"));
                }
            }
        }
        for (name, meta) in &self.work_kinds {
            if let Some(reason) = work_kind_error(name, meta) {
                return Err(reason);
            }
        }
        for (name, meta) in &self.delivery_kinds {
            if let Some(reason) = delivery_kind_error(name, meta) {
                return Err(reason);
            }
        }
        Ok(())
    }

    fn valid_for(&self, bench: &str) -> bool {
        self.validate_for(bench).is_ok()
    }
}

/// `0`, `0.0`, `0.0.0` and dot/zero-only strings are not usable manifest versions.
fn zero_version(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b == b'0' || b == b'.')
}

fn label_ok(value: &str) -> bool {
    let chars = value.chars().count();
    (1..=128).contains(&chars) && !value.trim().is_empty() && !value.chars().any(char::is_control)
}

fn work_kind_error(name: &str, meta: &Value) -> Option<String> {
    let fields = meta.as_object()?;
    if let Some(key) = fields.keys().find(|key| key.as_str() != "label") {
        return Some(format!("work_kinds.{name}: unknown field {key:?}"));
    }
    if let Some(label) = fields.get("label") {
        if !label.as_str().is_some_and(label_ok) {
            return Some(format!(
                "work_kinds.{name}.label: must be 1..=128 non-control characters and not blank"
            ));
        }
    }
    None
}

fn delivery_kind_error(name: &str, meta: &Value) -> Option<String> {
    let fields = meta.as_object()?;
    if let Some(key) = fields.keys().find(|key| {
        !matches!(
            key.as_str(),
            "auto_verify_capability"
                | "capabilities"
                | "auto_accept_on_verify_pass"
                | "dispatch_evidence_levels"
                | "require_spec_task_id_match"
        )
    }) {
        return Some(format!("delivery_kinds.{name}: unknown field {key:?}"));
    }
    if fields
        .get("auto_accept_on_verify_pass")
        .is_some_and(|value| value != false)
    {
        return Some(format!(
            "delivery_kinds.{name}.auto_accept_on_verify_pass: must be false or omitted"
        ));
    }
    let primary = match fields.get("auto_verify_capability") {
        None => None,
        Some(Value::String(value)) if id(value) => Some(value.as_str()),
        Some(_) => {
            return Some(format!(
                "delivery_kinds.{name}.auto_verify_capability: invalid identifier"
            ))
        }
    };
    if let Some(raw) = fields.get("capabilities") {
        let Some(capabilities) = raw.as_array() else {
            return Some(format!(
                "delivery_kinds.{name}.capabilities: must be an array of identifiers"
            ));
        };
        if capabilities.len() > 64 {
            return Some(format!(
                "delivery_kinds.{name}.capabilities: at most 64 entries"
            ));
        }
        let mut seen = BTreeSet::new();
        for capability in capabilities {
            let Some(capability) = capability.as_str() else {
                return Some(format!(
                    "delivery_kinds.{name}.capabilities: entries must be identifiers"
                ));
            };
            if !id(capability) {
                return Some(format!(
                    "delivery_kinds.{name}.capabilities: invalid identifier {capability:?}"
                ));
            }
            if Some(capability) == primary {
                return Some(format!(
                    "delivery_kinds.{name}.capabilities: repeats auto_verify_capability {capability:?}"
                ));
            }
            if !seen.insert(capability) {
                return Some(format!(
                    "delivery_kinds.{name}.capabilities: duplicate {capability:?}"
                ));
            }
        }
    }
    if let Some(raw) = fields.get("dispatch_evidence_levels") {
        let Some(levels) = raw.as_array() else {
            return Some(format!(
                "delivery_kinds.{name}.dispatch_evidence_levels: must be an array of identifiers"
            ));
        };
        if !(1..=16).contains(&levels.len()) {
            return Some(format!(
                "delivery_kinds.{name}.dispatch_evidence_levels: must contain 1..=16 entries"
            ));
        }
        let mut seen = BTreeSet::new();
        for level in levels {
            let Some(level) = level.as_str() else {
                return Some(format!(
                    "delivery_kinds.{name}.dispatch_evidence_levels: entries must be identifiers"
                ));
            };
            if !id(level) {
                return Some(format!(
                    "delivery_kinds.{name}.dispatch_evidence_levels: invalid identifier {level:?}"
                ));
            }
            if !seen.insert(level) {
                return Some(format!(
                    "delivery_kinds.{name}.dispatch_evidence_levels: duplicate {level:?}"
                ));
            }
        }
    }
    if let Some(raw) = fields.get("require_spec_task_id_match") {
        if !raw.is_boolean() {
            return Some(format!(
                "delivery_kinds.{name}.require_spec_task_id_match: must be a boolean"
            ));
        }
    }
    None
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
                | Self::ListKnowledge { .. }
                | Self::Knowledge(_)
                | Self::Roster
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
                Self::ListKnowledge {
                    kind, tag, query, ..
                } => {
                    kind.as_deref()
                        .is_none_or(|value| id(value) && value.len() <= 64)
                        && tag.as_deref().is_none_or(|value| text(value, 128))
                        && query.as_deref().is_none_or(|value| text(value, 512))
                }
                Self::Bind(bench, b) => {
                    id(bench)
                        && b.expected_revision >= 0
                        && b.manifest
                            .as_ref()
                            .map_or(b.expected_revision > 0, |m| m.valid_for(bench))
                }
                Self::CreateWork(w) => {
                    let mut seen_sources = BTreeSet::new();
                    let source_ok = w.source.is_none() || w.sources.is_empty();
                    let sources_ok = w.sources.len() <= 64
                        && w.source.iter().chain(w.sources.iter()).all(|source| {
                            id(&source.delivery_id)
                                && source.version > 0
                                && seen_sources
                                    .insert((source.delivery_id.as_str(), source.version))
                        });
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
                        && source_ok
                        && sources_ok
                }
                Self::Work(key) | Self::Delivery(key) | Self::Knowledge(key) => id(key),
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
                Self::DispatchGuard(work, g) => {
                    id(work)
                        && uuid(&g.guard_id)
                        && id(&g.delivery_id)
                        && g.work_version > 0
                        && g.lease_epoch > 0
                        && id(&g.manifest_version)
                        && id(&g.bench_id)
                        && id(&g.kind)
                        && sha256(&g.content_sha256)
                        && g.evidence_level.as_deref().is_none_or(id)
                        && g.ttl_secs.is_none_or(|t| {
                            (MIN_DISPATCH_GUARD_TTL_SECS as i64
                                ..=MAX_DISPATCH_GUARD_TTL_SECS as i64)
                                .contains(&t)
                        })
                }
                Self::ReleaseDispatchGuard(work, guard) => id(work) && uuid(guard),
                Self::ForceReleaseDispatchGuard {
                    work_id,
                    guard_id,
                    reason,
                } => id(work_id) && guard_id.as_deref().is_none_or(uuid) && text(reason, 512),
                Self::RecordKnowledge(entry) => {
                    id(&entry.entry_id)
                        && id(&entry.kind)
                        && entry.kind.len() <= 64
                        && text(&entry.title, 512)
                        && text(&entry.content, 64 * 1024)
                        && entry.tags.len() <= 32
                        && entry.tags.iter().all(|tag| text(tag, 128))
                        && entry.metadata.is_object()
                        && json_ok(&entry.metadata)
                }
                Self::Roster => true,
                Self::RecordSettlement(ev) => {
                    let source_ok = matches!(ev.source.as_str(), "problem_pass" | "reversal");
                    let is_reversal = ev.source == "reversal";
                    let reversal_ok = if is_reversal {
                        ev.points <= 0.0 && ev.reversal_of.as_deref().is_some_and(id)
                    } else {
                        ev.points >= 0.0 && ev.reversal_of.is_none()
                    };
                    let idem_ok = !ev.idempotency_key.is_empty()
                        && ev.idempotency_key.len() <= 256
                        && ev.idempotency_key.trim() == ev.idempotency_key
                        && !ev.idempotency_key.contains('\0');
                    let subject_ok = ev.subject.len() <= 256 && !ev.subject.contains('\0');
                    id(&ev.event_id)
                        && source_ok
                        && validate_member_id(&ev.member_id)
                            .is_ok_and(|valid| valid == ev.member_id)
                        && subject_ok
                        && ev.points.is_finite()
                        && ev
                            .ratio_snapshot
                            .is_none_or(|r| r.is_finite() && (0.0..=1.0).contains(&r))
                        && reversal_ok
                        && idem_ok
                        && ev.created_at.is_finite()
                        && ev.created_at >= 0.0
                }
            };
        valid
            .then_some(())
            .ok_or_else(|| DomainError::BadRequest("invalid_project_request".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_protocol_identifier_accepts_and_rejects_shared_vectors() {
        for valid in [
            "alpha",
            "lab725:holdout-check",
            "lean4:l1-glue",
            "v0.1.0",
            "proj:2026",
            "A",
            &"a".repeat(128),
        ] {
            assert!(
                is_valid_protocol_identifier(valid),
                "expected valid: {valid:?}"
            );
        }
        for invalid in [
            "",
            ".",
            "..",
            "a..b",
            ".dot",
            "-dash",
            "_under",
            "abc\n",
            "a/b",
            &"a".repeat(129),
        ] {
            assert!(
                !is_valid_protocol_identifier(invalid),
                "expected invalid: {invalid:?}"
            );
        }
    }

    #[test]
    fn settlement_event_validation_enforces_sign_and_reversal_invariants() {
        let base = SettlementEvent {
            event_id: "evt-1".into(),
            source: "problem_pass".into(),
            member_id: "Ada".into(),
            subject: "goldbach:L-demo".into(),
            points: 12.5,
            ratio_snapshot: Some(0.5),
            reversal_of: None,
            idempotency_key: "goldbach:sub-1:settle:Ada".into(),
            created_at: 100.0,
        };
        assert!(ProjectAction::RecordSettlement(base.clone())
            .validate("demo")
            .is_ok());

        let mut neg_pass = base.clone();
        neg_pass.points = -1.0;
        assert!(ProjectAction::RecordSettlement(neg_pass)
            .validate("demo")
            .is_err());

        let mut bad_source = base.clone();
        bad_source.source = "floor".into();
        assert!(ProjectAction::RecordSettlement(bad_source)
            .validate("demo")
            .is_err());

        let rev = SettlementEvent {
            event_id: "evt-2".into(),
            source: "reversal".into(),
            points: -12.5,
            ratio_snapshot: None,
            reversal_of: Some("evt-1".into()),
            idempotency_key: "reversal:evt-1".into(),
            ..base.clone()
        };
        assert!(ProjectAction::RecordSettlement(rev.clone())
            .validate("demo")
            .is_ok());

        let mut pos_rev = rev;
        pos_rev.points = 12.5;
        assert!(ProjectAction::RecordSettlement(pos_rev)
            .validate("demo")
            .is_err());
    }
}
