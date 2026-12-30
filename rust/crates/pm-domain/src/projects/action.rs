use super::{id, json_ok, ProjectAction, MAX_DISPATCH_GUARD_TTL_SECS, MIN_DISPATCH_GUARD_TTL_SECS};
use crate::{validate_member_id, DomainError};
use std::collections::BTreeSet;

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
