//! Goldbach submission-gateway surface (#416 A).
//!
//! Read side (first cut): mirrors `proofmesh/goldbach_host.py::gateway_snapshot`
//! — the plan view and the per-gap detail view the submission gateway consumes.
//! Settings defaults mirror the retired `admin.py` (`goldbach_account=""`,
//! `goldbach_claim_mode="disabled"`, `goldbach_submit_format="source"`); the
//! `submit_format` validation set lives with the wire contract in pm-router.
//!
//! Write/evidence side (second cut): the gateway report intake, the task
//! certificate view and the task credits view, mirroring the retired
//! `server.py` routes, `goldbach_host.gateway_report`,
//! `certificates.CertificateQueue.fetch`, `service.get_task_credits` and
//! `overlays.module_manifest`.

pub mod ops;
pub use ops::{RefluxCongestionService, SyncHealthService, TaskBreakerService};

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use pm_data::{
    DataError, GoldbachCertificateRow, GoldbachEvidenceRepository, GoldbachModuleManifest,
    GoldbachReadRepository, RuntimeSettingsRepository,
};
use pm_domain::{CertificateViewer, DomainError, RuntimeSettingRecord};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use pm_domain::CATALOGUE_PAUSE_TAG;

const SETTING_ACCOUNT: &str = "goldbach_account";
const SETTING_MODE: &str = "goldbach_claim_mode";
const SETTING_FORMAT: &str = "goldbach_submit_format";
const SETTING_ADMIN: &str = "admin";

/// `goldbach_host.GATEWAY_STATES`.
const GATEWAY_STATES: [&str; 12] = [
    "claiming",
    "claimed",
    "submitting",
    "submitted",
    "checking",
    "kernel_verified",
    "accepted",
    "rejected",
    "expired",
    "released",
    "error",
    "blocked",
];
const MAX_REPORT_JOBS: usize = 100;
const MAX_REPORT_TASK_LEN: usize = 200;
const MAX_DIAGNOSTIC_LEN: usize = 512;
const MAX_SUBMISSION_ID_LEN: usize = 128;
const MAX_SUMMARY_KEYS: usize = 32;
const MAX_SUMMARY_NESTED_KEYS: usize = 16;
const MAX_SUMMARY_TEXT_LEN: usize = 256;
const MAX_GITHUB_LOGIN_LEN: usize = 39;
const CERTIFICATE_AUTH_MESSAGE: &str = "certificate access requires task planner authorization";

/// Router-facing boundary for the gateway read surface.
#[async_trait]
pub trait GoldbachGatewaySurface: Send + Sync {
    async fn goldbach_plan(&self) -> Result<Value, DomainError>;

    async fn goldbach_gap(
        &self,
        gap: &str,
        submit_format: Option<&str>,
    ) -> Result<Value, DomainError>;

    /// Submission-gateway report intake (`POST /api/admin/goldbach/report`,
    /// #416 A): validates the payload against the retired `gateway_report`
    /// contract and keeps the normalized report, mirroring the retired Host's
    /// in-memory `admin_settings.gateway_report` slot.
    async fn goldbach_report(&self, body: Value) -> Result<Value, DomainError>;

    /// Task certificate view (`GET /api/tasks/<id>/certificate`, #416 A):
    /// queue status, READY extras and the `download=1` bundle, mirroring the
    /// retired `CertificateQueue.fetch`. `viewer` carries the `_task`
    /// authorization (admin or named-planner membership).
    async fn goldbach_certificate(
        &self,
        task_id: &str,
        download: bool,
        viewer: &CertificateViewer,
    ) -> Result<Value, DomainError>;

    /// Task credits view (`GET /api/tasks/<id>/credits`, #416 A): per-member
    /// attribution rows, the primary model/harness selection and the
    /// acknowledgment Markdown, mirroring the retired `get_task_credits`.
    async fn goldbach_credits(&self, task_id: &str) -> Result<Value, DomainError>;

    /// Latest normalized submission-gateway report accepted by
    /// `POST /api/admin/goldbach/report`, exposed in `GET /api/admin/overview` (#1003).
    fn latest_gateway_report(&self) -> Option<Value> {
        None
    }
}

pub struct GoldbachGatewayService<R, S> {
    repo: R,
    settings: S,
    certificates_enabled: bool,
    /// Latest normalized gateway report, mirroring the retired in-memory
    /// `admin_settings.gateway_report` slot (process-local by design).
    report: Mutex<Option<Value>>,
}

impl<R, S> GoldbachGatewayService<R, S>
where
    R: GoldbachReadRepository + GoldbachEvidenceRepository + 'static,
    S: RuntimeSettingsRepository + 'static,
{
    pub fn new(repo: R, settings: S, certificates_enabled: bool) -> Self {
        Self {
            repo,
            settings,
            certificates_enabled,
            report: Mutex::new(None),
        }
    }

    async fn controls(&self) -> Result<(String, String, String), DomainError> {
        let map = self
            .settings
            .read_runtime_settings(&[SETTING_ACCOUNT, SETTING_MODE, SETTING_FORMAT, SETTING_ADMIN])
            .await
            .map_err(DataError::into_domain)?;
        Ok((
            setting_text(&map, SETTING_ACCOUNT, ""),
            setting_text(&map, SETTING_MODE, "disabled"),
            setting_text(&map, SETTING_FORMAT, "source"),
        ))
    }
}

#[async_trait]
impl<R, S> GoldbachGatewaySurface for GoldbachGatewayService<R, S>
where
    R: GoldbachReadRepository + GoldbachEvidenceRepository + 'static,
    S: RuntimeSettingsRepository + 'static,
{
    async fn goldbach_plan(&self) -> Result<Value, DomainError> {
        let (account, mode, format) = self.controls().await?;
        let candidates = self
            .repo
            .goldbach_candidates()
            .await
            .map_err(DataError::into_domain)?;
        let preflight_candidates = candidates
            .iter()
            .filter(|row| row.preflight_passed)
            .map(|row| row.task_id.clone())
            .collect::<Vec<_>>();
        let candidates = candidates
            .into_iter()
            .map(|candidate| candidate.task_id)
            .collect::<Vec<_>>();
        Ok(json!({
            "account": account,
            "mode": mode,
            "submit_format": format,
            "candidates": candidates,
            "preflight_candidates":preflight_candidates,
        }))
    }

    async fn goldbach_gap(
        &self,
        gap: &str,
        submit_format: Option<&str>,
    ) -> Result<Value, DomainError> {
        let (account, mode, stored_format) = self.controls().await?;
        let format = submit_format.unwrap_or(stored_format.as_str());
        let snapshot = self
            .repo
            .goldbach_task_snapshot(gap)
            .await
            .map_err(DataError::into_domain)?;
        let Some(snapshot) = snapshot else {
            return Err(DomainError::NotFound(format!("task {gap}")));
        };
        let tags: Vec<String> = serde_json::from_str(&snapshot.tags).unwrap_or_default();
        let catalogue_paused = tags.iter().any(|tag| tag == CATALOGUE_PAUSE_TAG);
        let source = snapshot.source_for_format(format, self.certificates_enabled);
        let imports: Value =
            serde_json::from_str(&snapshot.imports).unwrap_or(Value::Array(Vec::new()));
        Ok(json!({
            "account": account,
            "mode": mode,
            "submit_format": format,
            "task_id": snapshot.task_id,
            "backend": snapshot.backend,
            "frozen_statement": snapshot.frozen_statement,
            "shared_prelude": snapshot.shared_prelude,
            "module_name": snapshot.module_name,
            "merge_version": snapshot.merge_version,
            "status": snapshot.status,
            "dispatch_enabled": snapshot.dispatch_enabled,
            "root": snapshot.root,
            "progress": snapshot.progress,
            "certificate_ready": snapshot.certificate_ready,
            "source": source,
            "catalogue_paused": catalogue_paused,
            "imports": imports,
        }))
    }

    async fn goldbach_report(&self, body: Value) -> Result<Value, DomainError> {
        let normalized = validate_gateway_report(&body)?;
        match self.report.lock() {
            Ok(mut slot) => *slot = Some(normalized),
            Err(_) => return Err(DomainError::Internal("report slot poisoned".into())),
        }
        Ok(json!({"ok": true}))
    }

    fn latest_gateway_report(&self) -> Option<Value> {
        self.report.lock().ok().and_then(|slot| slot.clone())
    }

    async fn goldbach_certificate(
        &self,
        task_id: &str,
        download: bool,
        viewer: &CertificateViewer,
    ) -> Result<Value, DomainError> {
        // Retired `_task`: only admin/planner roles; a named planner must own
        // or co-plan the task. Role check first, so an unauthorized role gets
        // 403 even for an unknown task.
        if !viewer.role_allowed {
            return Err(DomainError::Forbidden(CERTIFICATE_AUTH_MESSAGE.into()));
        }
        let row = self
            .repo
            .goldbach_certificate_row(task_id)
            .await
            .map_err(DataError::into_domain)?;
        let Some(row) = row else {
            return Err(DomainError::NotFound(format!("task {task_id}")));
        };
        if !viewer.is_admin && !task_membership_covers(&row, viewer.member_id.as_deref()) {
            return Err(DomainError::Forbidden(CERTIFICATE_AUTH_MESSAGE.into()));
        }
        // Retired fetch: no job, a stale merge version or no merged source all
        // collapse to NOT_QUEUED.
        let not_queued = match (row.job_merge_version, row.merged_source.as_deref()) {
            (None, _) => true,
            (Some(job_version), source) => {
                job_version != row.task_merge_version || source.unwrap_or("").is_empty()
            }
        };
        if not_queued {
            return Ok(json!({
                "task_id": task_id,
                "task_status": row.task_status,
                "status": "NOT_QUEUED",
            }));
        }
        // A CLAIMED lease past its deadline reads as FAILED (attempts spent)
        // or QUEUED (retryable); the adjustment is display-only.
        let mut status = row.job_status.clone().unwrap_or_default();
        if status == "CLAIMED"
            && row
                .job_lease_expires_at
                .is_some_and(|lease| lease <= now_epoch_seconds())
        {
            status = if row.job_attempts.unwrap_or(0) >= 3 {
                "FAILED".to_string()
            } else {
                "QUEUED".to_string()
            };
        }
        let mut result = json!({
            "task_id": task_id,
            "task_status": row.task_status,
            "status": status,
            "module": row.module_name,
            "merge_version": row.job_merge_version,
            "source_sha256": row.job_source_sha256,
            "baseline": parse_json_field(row.job_baseline_json.as_deref())?,
            "attempts": row.job_attempts,
            "diagnostic": row.job_diagnostic,
        });
        if result["status"] == "READY" {
            result["kproof_sha256"] = row
                .job_artifact_sha256
                .clone()
                .map_or(Value::Null, Value::from);
            result["dependencies"] = parse_json_field(row.job_dependency_json.as_deref())?;
            result["worker_image"] = row.job_image.clone().map_or(Value::Null, Value::from);
            if download {
                result["overlays"] = json!(
                    self.overlay_manifests(row.job_overlay_modules.as_deref())
                        .await?
                );
                result["lean"] = json!(row.merged_source);
                result["statement"] = json!(row.frozen_statement);
                let artifact = self
                    .repo
                    .goldbach_certificate_artifact(&row)
                    .await
                    .map_err(DataError::into_domain)?;
                let Some(artifact) = artifact else {
                    return Err(DomainError::Conflict(
                        "certificate changed or unavailable".into(),
                    ));
                };
                result["kproof"] = json!(STANDARD.encode(artifact));
            }
        }
        Ok(result)
    }

    async fn goldbach_credits(&self, task_id: &str) -> Result<Value, DomainError> {
        // Retired `required()` gate: an unknown task is 404 before aggregation.
        if !self
            .repo
            .goldbach_task_exists(task_id)
            .await
            .map_err(DataError::into_domain)?
        {
            return Err(DomainError::NotFound(format!("task {task_id}")));
        }
        let rows = self
            .repo
            .goldbach_credit_rows(task_id)
            .await
            .map_err(DataError::into_domain)?;
        let contributors: Vec<Value> = rows
            .iter()
            .map(|row| {
                json!({
                    "contributor": row.contributor,
                    "model_id": row.model_id,
                    "model_family": row.model_family,
                    "harness": row.harness,
                    "harness_version": row.harness_version,
                    "verified_leaves": row.verified_leaves,
                    "decompositions": row.decompositions,
                })
            })
            .collect();
        let mut models: BTreeMap<&str, i64> = BTreeMap::new();
        let mut harnesses: BTreeMap<&str, i64> = BTreeMap::new();
        let mut lines: Vec<String> = Vec::new();
        for row in &rows {
            let count = row.verified_leaves + row.decompositions;
            *models.entry(row.model_id.as_str()).or_default() += count;
            *harnesses.entry(row.harness.as_str()).or_default() += count;
            let line = format!(
                "{} | {} ({}) | {} {} | {} verified leaves, {} decompositions",
                row.contributor,
                row.model_id,
                row.model_family,
                row.harness,
                // Legacy free-form identities keep the retired `None` spelling
                // on NULL harness versions inside the Markdown line only.
                row.harness_version.as_deref().unwrap_or("None"),
                row.verified_leaves,
                row.decompositions,
            );
            lines.push(format!(
                "    {}",
                collapse_whitespace(&pm_domain::clean_peer_text(&line))
            ));
        }
        let model = primary_of(&models);
        let harness = primary_of(&harnesses);
        let mut markdown = vec![
            "### ProofMesh attribution".to_string(),
            String::new(),
            format!(
                "    Primary model: {}",
                collapse_whitespace(&pm_domain::clean_peer_text(&model))
            ),
            format!(
                "    Primary harness: {}",
                collapse_whitespace(&pm_domain::clean_peer_text(&harness))
            ),
            String::new(),
        ];
        if lines.is_empty() {
            markdown.push("No credited contributions yet.".to_string());
        } else {
            markdown.extend(lines);
        }
        // The retired response also embedded the task-scoped leaderboard report
        // (`_build_contribution_report`); member scoring now lives in the live
        // snapshot contract, so this surface keeps the attribution fields only.
        Ok(json!({
            "primary_model": model,
            "primary_harness": harness,
            "contributors": contributors,
            "attribution_markdown": markdown.join("\n"),
        }))
    }
}

impl<R, S> GoldbachGatewayService<R, S>
where
    R: GoldbachReadRepository + GoldbachEvidenceRepository + 'static,
    S: RuntimeSettingsRepository + 'static,
{
    /// Overlay module manifests for the download bundle: every `name@sha256`
    /// reference must resolve in `verifier_modules` (retired `module_manifest`).
    async fn overlay_manifests(
        &self,
        overlay_modules: Option<&str>,
    ) -> Result<Vec<Value>, DomainError> {
        let references: Vec<String> = match parse_json_field(overlay_modules)? {
            Value::Array(items) => items
                .into_iter()
                .map(|item| {
                    item.as_str().map(str::to_string).ok_or_else(|| {
                        DomainError::Internal("invalid overlay module reference".into())
                    })
                })
                .collect::<Result<_, _>>()?,
            _ => return Err(DomainError::Internal("invalid overlay module list".into())),
        };
        let mut manifests = Vec::with_capacity(references.len());
        for reference in references {
            let Some((name, version)) = split_module_ref(&reference) else {
                return Err(DomainError::Internal(format!(
                    "invalid overlay module reference {reference}"
                )));
            };
            let manifest = self
                .repo
                .goldbach_module_manifest(name, version)
                .await
                .map_err(DataError::into_domain)?;
            let Some(manifest) = manifest else {
                return Err(DomainError::NotFound(format!("module {reference}")));
            };
            manifests.push(module_manifest_json(&manifest));
        }
        Ok(manifests)
    }
}

/// Retired `certificates._task` membership: owner or co-planner covers the
/// named planner; an unnamed Host token (`member_id == None`) always passes.
fn task_membership_covers(row: &GoldbachCertificateRow, member: Option<&str>) -> bool {
    let Some(member) = member else {
        return true;
    };
    if row.owner_planner.as_deref() == Some(member) {
        return true;
    }
    serde_json::from_str::<Value>(&row.co_planners)
        .ok()
        .and_then(|value| value.as_array().cloned())
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str().map(str::to_string))
        .any(|owner| owner == member)
}

fn now_epoch_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or_default()
}

fn parse_json_field(text: Option<&str>) -> Result<Value, DomainError> {
    match text {
        None => Ok(Value::Null),
        Some(text) => serde_json::from_str(text)
            .map_err(|err| DomainError::Internal(format!("invalid stored JSON: {err}"))),
    }
}

/// `overlays.MODULE_REF`: `<module_name>@<64 lowercase hex>`.
fn split_module_ref(reference: &str) -> Option<(&str, &str)> {
    let (name, version) = reference.split_once('@')?;
    if name.is_empty()
        || version.len() != 64
        || !version
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return None;
    }
    Some((name, version))
}

fn module_manifest_json(manifest: &GoldbachModuleManifest) -> Value {
    json!({
        "module_name": manifest.module_name,
        "version_sha256": manifest.version_sha256,
        "source": manifest.source,
        "toolchain": manifest.toolchain,
        "mathlib_rev": manifest.mathlib_rev,
        "dependencies": serde_json::from_str::<Value>(&manifest.dependencies).unwrap_or(Value::Null),
        "static_imports": serde_json::from_str::<Value>(&manifest.static_imports).unwrap_or(Value::Null),
        "seq": manifest.seq,
        "content_sha256": manifest.content_sha256,
    })
}

/// Retired `primary(counts)`: largest total first, name ascending on ties.
fn primary_of(counts: &BTreeMap<&str, i64>) -> String {
    counts
        .iter()
        .min_by(|(name_a, count_a), (name_b, count_b)| {
            count_b.cmp(count_a).then_with(|| name_a.cmp(name_b))
        })
        .map(|(name, _)| name.to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Port of `goldbach_host.gateway_report` + `_validate_summary_block`: strict
/// key sets, bounds and value shapes. Returns the normalized payload the
/// retired Host kept on `admin_settings.gateway_report`.
fn validate_gateway_report(body: &Value) -> Result<Value, DomainError> {
    let invalid = || DomainError::BadRequest("invalid gateway report".into());
    let Some(map) = body.as_object() else {
        return Err(invalid());
    };
    if !map.contains_key("jobs")
        || !map
            .keys()
            .all(|key| matches!(key.as_str(), "jobs" | "outbox" | "sync_metrics"))
    {
        return Err(invalid());
    }
    let jobs = map
        .get("jobs")
        .and_then(Value::as_array)
        .filter(|jobs| jobs.len() <= MAX_REPORT_JOBS)
        .ok_or_else(invalid)?;
    let mut normalized = serde_json::Map::new();
    normalized.insert(
        "jobs".to_string(),
        Value::Array(
            jobs.iter()
                .map(validate_gateway_job)
                .collect::<Result<_, _>>()?,
        ),
    );
    normalized.insert("at".to_string(), json!(now_epoch_seconds()));
    for key in ["outbox", "sync_metrics"] {
        if let Some(block) = map.get(key) {
            normalized.insert(key.to_string(), validate_summary_block(block, key)?);
        }
    }
    Ok(Value::Object(normalized))
}

/// One gateway job entry: exactly the retired key set with per-field bounds.
fn validate_gateway_job(job: &Value) -> Result<Value, DomainError> {
    let invalid = || DomainError::BadRequest("invalid gateway job".into());
    let Some(map) = job.as_object() else {
        return Err(invalid());
    };
    const JOB_KEYS: [&str; 7] = [
        "task",
        "account",
        "state",
        "version",
        "submission_id",
        "published_sha",
        "diagnostic",
    ];
    if map.len() != JOB_KEYS.len() || !JOB_KEYS.iter().all(|key| map.contains_key(*key)) {
        return Err(invalid());
    }
    let task = map
        .get("task")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if task.chars().count() > MAX_REPORT_TASK_LEN || !pm_domain::is_goldbach_gap_id(task) {
        return Err(invalid());
    }
    let account = map
        .get("account")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if !is_github_login(account) {
        return Err(invalid());
    }
    let state = map
        .get("state")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if !GATEWAY_STATES.contains(&state) {
        return Err(invalid());
    }
    // `type(job["version"]) is int`: integers only — no bools, no floats.
    if map
        .get("version")
        .and_then(Value::as_i64)
        .is_none_or(|version| version < 0)
    {
        return Err(invalid());
    }
    let submission_id = map
        .get("submission_id")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if submission_id.chars().count() > MAX_SUBMISSION_ID_LEN
        || !submission_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return Err(invalid());
    }
    let published_sha = map
        .get("published_sha")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if !(published_sha.is_empty()
        || (published_sha.len() == 40
            && published_sha
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())))
    {
        return Err(invalid());
    }
    let diagnostic = map
        .get("diagnostic")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if diagnostic.chars().count() > MAX_DIAGNOSTIC_LEN {
        return Err(invalid());
    }
    Ok(job.clone())
}

/// Port of `goldbach_host._validate_summary_block`: bounded key/value shapes.
/// Top-level values may be bool/int/float or short strings; nested values are
/// strictly numeric (Python `type(nv) not in (int, float)` rejects bools).
fn validate_summary_block(block: &Value, label: &str) -> Result<Value, DomainError> {
    let invalid = |what: &str| DomainError::BadRequest(format!("invalid gateway {label} {what}"));
    let Some(map) = block
        .as_object()
        .filter(|map| map.len() <= MAX_SUMMARY_KEYS)
    else {
        return Err(invalid("block"));
    };
    let mut cleaned = serde_json::Map::new();
    for (key, value) in map {
        if !is_summary_key(key) {
            return Err(invalid("key"));
        }
        if value.is_boolean() || value.is_number() {
            cleaned.insert(key.clone(), value.clone());
        } else if let Some(text) = value
            .as_str()
            .filter(|text| text.chars().count() <= MAX_SUMMARY_TEXT_LEN)
        {
            cleaned.insert(key.clone(), json!(text));
        } else if let Some(nested) = value
            .as_object()
            .filter(|nested| nested.len() <= MAX_SUMMARY_NESTED_KEYS)
        {
            let mut inner = serde_json::Map::new();
            for (nested_key, nested_value) in nested {
                if !is_summary_key(nested_key) {
                    return Err(invalid("nested key"));
                }
                if !nested_value.is_number() {
                    return Err(invalid("nested value"));
                }
                inner.insert(nested_key.clone(), nested_value.clone());
            }
            cleaned.insert(key.clone(), Value::Object(inner));
        } else {
            return Err(invalid("value"));
        }
    }
    Ok(Value::Object(cleaned))
}

/// `[A-Za-z0-9_]{1,64}` summary key.
fn is_summary_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// `goldbach_runtime.GITHUB_LOGIN`:
/// `[A-Za-z0-9](?:[A-Za-z0-9-]{0,37}[A-Za-z0-9])?`.
fn is_github_login(value: &str) -> bool {
    let chars: Vec<char> = value.chars().collect();
    if !(1..=MAX_GITHUB_LOGIN_LEN).contains(&chars.len()) {
        return false;
    }
    if !chars[0].is_ascii_alphanumeric() {
        return false;
    }
    if chars.len() > 1 && !chars[chars.len() - 1].is_ascii_alphanumeric() {
        return false;
    }
    chars
        .get(1..chars.len().saturating_sub(1))
        .into_iter()
        .flatten()
        .all(|ch| ch.is_ascii_alphanumeric() || *ch == '-')
}

fn setting_text(map: &BTreeMap<String, RuntimeSettingRecord>, name: &str, default: &str) -> String {
    if let Some(value) = map
        .get(name)
        .and_then(|record| serde_json::from_str::<String>(&record.value_json).ok())
    {
        return value;
    }
    map.get(SETTING_ADMIN)
        .and_then(|record| serde_json::from_str::<Value>(&record.value_json).ok())
        .and_then(|admin| admin.get(name).and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| default.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_job() -> Value {
        json!({
            "task": "L-1-2",
            "account": "goldbach-bot",
            "state": "submitted",
            "version": 3,
            "submission_id": "sub_1",
            "published_sha": "",
            "diagnostic": "",
        })
    }

    #[test]
    fn report_accepts_minimal_payload() {
        let body = json!({"jobs": [valid_job()]});
        let normalized = validate_gateway_report(&body).expect("valid report");
        assert_eq!(
            normalized["jobs"].as_array().map_or(0, |jobs| jobs.len()),
            1
        );
        assert!(normalized["at"].as_f64().unwrap_or_default() > 0.0);
    }

    #[test]
    fn report_rejects_unknown_top_level_keys() {
        let body = json!({"jobs": [], "extra": 1});
        assert!(matches!(
            validate_gateway_report(&body),
            Err(DomainError::BadRequest(_))
        ));
    }

    #[test]
    fn report_rejects_job_over_limit() {
        let jobs: Vec<Value> = (0..101).map(|_| valid_job()).collect();
        assert!(matches!(
            validate_gateway_report(&json!({"jobs": jobs})),
            Err(DomainError::BadRequest(_))
        ));
    }

    #[test]
    fn report_rejects_bad_state_and_login() {
        let mut job = valid_job();
        job["state"] = json!("bogus");
        assert!(validate_gateway_report(&json!({"jobs": [job]})).is_err());
        let mut job = valid_job();
        job["account"] = json!("-bad");
        assert!(validate_gateway_report(&json!({"jobs": [job]})).is_err());
    }

    #[test]
    fn report_rejects_extra_job_keys() {
        let mut job = valid_job();
        job["extra"] = json!(1);
        assert!(validate_gateway_report(&json!({"jobs": [job]})).is_err());
    }

    #[test]
    fn report_rejects_float_version() {
        let mut job = valid_job();
        job["version"] = json!(3.0);
        assert!(validate_gateway_report(&json!({"jobs": [job]})).is_err());
    }

    #[test]
    fn summary_blocks_enforce_bounds() {
        let ok = json!({
            "jobs": [],
            "outbox": {"k1": 1, "k2": "text", "k3": true, "k4": {"n": 2}},
        });
        assert!(validate_gateway_report(&ok).is_ok());
        let too_many: BTreeMap<String, Value> = (0..33)
            .map(|index| (format!("k{index}"), json!(1)))
            .collect();
        assert!(matches!(
            validate_gateway_report(&json!({"jobs": [], "outbox": too_many})),
            Err(DomainError::BadRequest(_))
        ));
        // Nested values are strictly numeric: bools are rejected.
        let nested = json!({"jobs": [], "outbox": {"k": {"n": true}}});
        assert!(validate_gateway_report(&nested).is_err());
    }

    #[test]
    fn github_login_shape() {
        assert!(is_github_login("a"));
        assert!(is_github_login("Goldbach-Bot"));
        assert!(!is_github_login(""));
        assert!(!is_github_login("-abc"));
        assert!(!is_github_login("abc-"));
        assert!(!is_github_login(&"a".repeat(40)));
    }

    #[test]
    fn primary_picks_largest_count_then_name() {
        let mut counts: BTreeMap<&str, i64> = BTreeMap::new();
        counts.insert("zeta", 3);
        counts.insert("alpha", 3);
        counts.insert("beta", 1);
        assert_eq!(primary_of(&counts), "alpha");
        let empty: BTreeMap<&str, i64> = BTreeMap::new();
        assert_eq!(primary_of(&empty), "unknown");
    }

    #[test]
    fn module_ref_shape() {
        let sha = "a".repeat(64);
        assert_eq!(
            split_module_ref(&format!("Mod@{sha}")),
            Some(("Mod", sha.as_str()))
        );
        assert_eq!(split_module_ref("Mod"), None);
        assert_eq!(split_module_ref(&format!("Mod@{}", "A".repeat(64))), None);
    }

    #[test]
    fn setting_text_prefers_individual_row_and_falls_back_to_admin_blob() {
        let mut map = BTreeMap::new();
        assert_eq!(setting_text(&map, SETTING_ACCOUNT, ""), "");
        assert_eq!(setting_text(&map, SETTING_MODE, "disabled"), "disabled");

        map.insert(
            SETTING_ADMIN.to_string(),
            RuntimeSettingRecord {
                name: SETTING_ADMIN.to_string(),
                value_json: json!({
                    "goldbach_account": "legacy-acct",
                    "goldbach_claim_mode": "before_submit",
                    "goldbach_submit_format": 123,
                })
                .to_string(),
                version: 1,
            },
        );
        assert_eq!(setting_text(&map, SETTING_ACCOUNT, ""), "legacy-acct");
        assert_eq!(
            setting_text(&map, SETTING_MODE, "disabled"),
            "before_submit"
        );
        assert_eq!(setting_text(&map, SETTING_FORMAT, "source"), "source");

        map.insert(
            SETTING_ACCOUNT.to_string(),
            RuntimeSettingRecord {
                name: SETTING_ACCOUNT.to_string(),
                value_json: json!("explicit-acct").to_string(),
                version: 2,
            },
        );
        assert_eq!(setting_text(&map, SETTING_ACCOUNT, ""), "explicit-acct");
        assert_eq!(
            setting_text(&map, SETTING_MODE, "disabled"),
            "before_submit"
        );
    }
}
