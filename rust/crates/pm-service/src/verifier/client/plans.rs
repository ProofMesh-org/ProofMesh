//! Same-host `PM_VERIFY_PLANS` atomic staging, cleanup, and status-verified orphan GC (`C-048`).

use super::{
    is_safe_abs_path, SameHostPlanConfig, VerifierLeanPayload, VerifierRequestEnvelope,
    MAX_SAME_HOST_PLAN_BYTES,
};
use pm_domain::DomainError;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

static PLAN_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
const MAX_SWEEP_ENTRIES: usize = 512;
const HARD_EXPIRE_AGE: Duration = Duration::from_secs(24 * 3600);

#[derive(Deserialize)]
struct StagedPlanHeader {
    request: VerifierRequestEnvelope,
}

pub(super) struct StalePlanScan {
    pub removed_immediately: usize,
    pub candidates: Vec<(PathBuf, VerifierRequestEnvelope)>,
}

pub(super) fn same_host_plan_path(plans_dir: &Path, request_id: &str) -> PathBuf {
    let file_name = format!(
        "{}.json",
        hex::encode(Sha256::digest(request_id.as_bytes()))
    );
    plans_dir.join(file_name)
}

pub(super) fn payload_requires_mathlib(payload: &VerifierLeanPayload) -> bool {
    if payload
        .allowed_imports
        .iter()
        .any(|m| m == "Mathlib" || m.starts_with("Mathlib."))
    {
        return true;
    }
    let Ok(visible) = crate::mcp::skeleton::visible_lean_source(&payload.source) else {
        // Fail closed to Mathlib memory floor when comments/literals cannot be scanned.
        return true;
    };
    visible.lines().any(|line| {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("import") else {
            return false;
        };
        rest.starts_with(char::is_whitespace)
            && rest
                .split_whitespace()
                .any(|tok| tok == "Mathlib" || tok.starts_with("Mathlib."))
    })
}

pub(super) fn encode_same_host_lean_plan(
    cfg: &SameHostPlanConfig,
    payload: &VerifierLeanPayload,
) -> Result<Vec<u8>, DomainError> {
    if !is_safe_abs_path(&cfg.plans_dir) {
        return Err(DomainError::Internal(
            "invalid same-host plans directory".into(),
        ));
    }
    const MATHLIB_MIN_MEMORY_MB: u32 = 8192;
    let requires_mathlib = payload_requires_mathlib(payload);
    let memory_mb = if requires_mathlib {
        cfg.memory_mb.max(MATHLIB_MIN_MEMORY_MB)
    } else {
        cfg.memory_mb
    };
    let mut plan = json!({
        "request": payload.request,
        "source": payload.source,
        "signatures": payload.signatures,
        "allowed_imports": payload.allowed_imports,
        "lean": cfg.lean,
        "directory": cfg.directory,
        "revision": cfg.revision,
        "toolchain": cfg.toolchain,
        "manifest_sha256": cfg.manifest_sha256,
        "timeout_secs": cfg.timeout_secs,
        "memory_mb": memory_mb,
    });
    if let Some(lake) = &cfg.lake {
        plan["lake"] = json!(lake);
    }
    if let Some(target_module) = &payload.target_module {
        plan["target_module"] = json!(target_module);
    }
    let mut bytes = serde_json::to_vec(&plan)
        .map_err(|err| DomainError::Internal(format!("serialize lean plan: {err}")))?;
    bytes.push(b'\n');
    if bytes.len() > MAX_SAME_HOST_PLAN_BYTES {
        return Err(DomainError::BadRequest(format!(
            "assembled same-host Lean plan is {} bytes, exceeds {MAX_SAME_HOST_PLAN_BYTES} bytes",
            bytes.len()
        )));
    }

    Ok(bytes)
}

pub(super) fn write_same_host_lean_plan_sync(
    cfg: &SameHostPlanConfig,
    payload: &VerifierLeanPayload,
) -> Result<PathBuf, DomainError> {
    let bytes = encode_same_host_lean_plan(cfg, payload)?;
    let final_path = same_host_plan_path(&cfg.plans_dir, &payload.request.request_id);
    let file_name = final_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("plan.json");
    let pid = std::process::id();
    let mut attempt = 0u32;
    let (temp_path, mut file) = loop {
        let seq = PLAN_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let candidate = cfg
            .plans_dir
            .join(format!(".{file_name}.tmp-{pid}-{nanos}-{seq}"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o640);
        }
        match opts.open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && attempt < 32 => {
                attempt += 1;
            }
            Err(err) => {
                return Err(DomainError::ServiceUnavailable(format!(
                    "failed to stage same-host plan: {err}"
                )));
            }
        }
    };
    let write_res = file.write_all(&bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp_path);
        return Err(DomainError::ServiceUnavailable(format!(
            "failed to write same-host plan: {err}"
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Apply 0o640 explicitly so a restrictive process umask (e.g. systemd
        // `UMask=0077`) does not block a shared-group `pm-worker` UID from
        // reading the staged plan file.
        if let Err(err) = fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o640)) {
            let _ = fs::remove_file(&temp_path);
            return Err(DomainError::ServiceUnavailable(format!(
                "failed to set same-host plan permissions: {err}"
            )));
        }
    }
    if let Err(err) = fs::rename(&temp_path, &final_path) {
        let _ = fs::remove_file(&temp_path);
        return Err(DomainError::ServiceUnavailable(format!(
            "failed to commit same-host plan: {err}"
        )));
    }
    Ok(final_path)
}

pub(super) async fn write_same_host_lean_plan(
    cfg: &SameHostPlanConfig,
    payload: &VerifierLeanPayload,
) -> Result<PathBuf, DomainError> {
    let cfg = cfg.clone();
    let payload = payload.clone();
    tokio::task::spawn_blocking(move || write_same_host_lean_plan_sync(&cfg, &payload))
        .await
        .map_err(|err| DomainError::Internal(format!("same-host plan task failed: {err}")))?
}

pub(super) async fn remove_same_host_plan(path: PathBuf) -> bool {
    tokio::task::spawn_blocking(move || fs::remove_file(path).is_ok())
        .await
        .unwrap_or(false)
}

/// Scans up to `MAX_SWEEP_ENTRIES` files in `plans_dir`:
/// - deletes `.tmp-*` staging files older than `min_age`;
/// - skips pending proof inputs, including files older than 24h;
/// - deletes other `*.json` files older than `max(24h, min_age)`;
/// - parses `request: VerifierRequestEnvelope` from `*.json` aged `min_age..24h`
///   so the caller can verify status with `pm-verifier-server` before deleting.
pub(super) fn scan_stale_same_host_plans_sync(
    plans_dir: &Path,
    min_age: Duration,
    protected: &BTreeSet<PathBuf>,
) -> StalePlanScan {
    let mut scan = StalePlanScan {
        removed_immediately: 0,
        candidates: Vec::new(),
    };
    if !is_safe_abs_path(plans_dir) {
        return scan;
    }
    let Ok(entries) = fs::read_dir(plans_dir) else {
        return scan;
    };
    let now = SystemTime::now();
    let hard_age = HARD_EXPIRE_AGE.max(min_age);
    for entry in entries.take(MAX_SWEEP_ENTRIES) {
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let age = meta
            .modified()
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .unwrap_or(Duration::ZERO);
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let is_temp =
            name.starts_with(".tmp-") || (name.starts_with('.') && name.contains(".tmp-"));
        if is_temp {
            if age >= min_age && fs::remove_file(&path).is_ok() {
                scan.removed_immediately += 1;
            }
            continue;
        }
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        if protected.contains(&path) {
            continue;
        }
        if age >= hard_age {
            if fs::remove_file(&path).is_ok() {
                scan.removed_immediately += 1;
            }
            continue;
        }
        if age < min_age {
            continue;
        }
        if meta.len() > MAX_SAME_HOST_PLAN_BYTES as u64 {
            tracing::warn!(path = %path.display(), "oversized same-host plan skipped until 24h expiry");
            continue;
        }
        match fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<StagedPlanHeader>(&bytes).ok())
        {
            Some(header) => scan.candidates.push((path, header.request)),
            None => {
                tracing::warn!(path = %path.display(), "unreadable same-host plan deferred to 24h expiry");
            }
        }
    }
    scan
}
