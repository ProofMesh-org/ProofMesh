//! Pure validation and capability sanitization for Phase 2 verifier control plane.

mod bounds;

pub use bounds::MAX_CAPABILITIES_BYTES;

use pm_domain::{DomainError, InventoryBatch, MemoryTier, HOST_VERSION};
use serde::Deserialize;
use serde_json::{Map, Value};

pub const KINDS: &[&str] = &["L1", "L2", "AXIOMS"];
pub const BASE_KINDS: &[&str] = &["L1", "AXIOMS"];
pub const JOB_CLASSES: &[&str] = &["SHORT", "LONG"];
pub const MAX_WORKER_CONCURRENCY: i32 = 1024;

/// Parsed validated capability metadata extracted from a worker heartbeat.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidatedCapabilities {
    pub sanitized_json: String,
    pub protocol_version: Option<u64>,
    pub declared_kinds: Option<Vec<String>>,
    pub declared_classes: Option<Vec<String>>,
    pub memory_pressure_paused: bool,
    pub only_own: bool,
    pub participant_shared_drafts: bool,
    pub hardware: Option<Value>,
}

/// Validate worker identity aligned with `proofmesh/worker_protocol.py` and `admission.py:WORKER`.
pub fn validate_worker_identity(worker_id: &str, backend: &str) -> Result<(), DomainError> {
    let bytes = worker_id.as_bytes();
    let valid_id = !bytes.is_empty()
        && bytes.len() <= 80
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if !valid_id {
        return Err(DomainError::BadRequest("invalid worker_id".into()));
    }
    if !matches!(backend, "lean" | "mock") {
        return Err(DomainError::BadRequest(
            "backend must be lean or mock".into(),
        ));
    }
    Ok(())
}

/// Parse strict `X.Y.Z` release semver (with optional leading `v` or `-prerelease`/`+build`).
pub fn parse_semver(version: &str) -> Option<(u64, u64, u64)> {
    let stripped = version.strip_prefix('v').unwrap_or(version);
    let core = stripped
        .split_once(['-', '+'])
        .map(|(head, _)| head)
        .unwrap_or(stripped);
    let mut parts = core.split('.');
    let major = parse_semver_part(parts.next()?)?;
    let minor = parse_semver_part(parts.next()?)?;
    let patch = parse_semver_part(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn parse_semver_part(part: &str) -> Option<u64> {
    if part.is_empty()
        || !part.bytes().all(|b| b.is_ascii_digit())
        || (part.len() > 1 && part.starts_with('0'))
    {
        return None;
    }
    part.parse().ok()
}

/// Validate worker version aligned with `proofmesh/verifier_pool.py::record_heartbeat`.
pub fn validate_worker_version(backend: &str, raw: &str) -> Result<String, DomainError> {
    if raw.len() > 40 {
        return Err(DomainError::BadRequest(
            "worker_version must be a string of at most 40 bytes".into(),
        ));
    }
    let trimmed = raw.trim();
    let version = if trimmed.is_empty() {
        "unknown"
    } else {
        trimmed
    };
    if !version.chars().all(|c| !c.is_control()) {
        return Err(DomainError::BadRequest("invalid worker_version".into()));
    }
    if backend == "lean" && version != "unknown" && parse_semver(version).is_none() {
        return Err(DomainError::BadRequest(
            "lean worker_version must be a release version such as 2.11.0".into(),
        ));
    }
    Ok(version.to_string())
}

/// Aligned with `#274`: workers declaring `protocol_version` manage compatibility by protocol,
/// so `update_available` is `false`; legacy workers compare release semver against `HOST_VERSION`.
pub fn worker_update_available(worker_version: &str, protocol_version: Option<u64>) -> bool {
    if protocol_version.is_some() {
        return false;
    }
    parse_semver(worker_version)
        .zip(parse_semver(HOST_VERSION))
        .is_some_and(|(worker, host)| worker < host)
}

/// Effective job kinds aligned with `proofmesh/verifier_pool.py::worker_kinds`.
pub fn effective_worker_kinds(
    backend: &str,
    worker_version: &str,
    declared: Option<&[String]>,
    protocol_version: Option<u64>,
) -> Vec<String> {
    let mut kinds: Vec<String> = match declared {
        Some(list) => KINDS
            .iter()
            .filter(|k| list.iter().any(|item| item == *k))
            .map(|k| (*k).to_string())
            .collect(),
        None => BASE_KINDS.iter().map(|k| (*k).to_string()).collect(),
    };
    if backend == "lean"
        && protocol_version.is_none()
        && !matches!(parse_semver(worker_version), Some(v) if v >= (2, 10, 0))
    {
        kinds.retain(|k| k == "L2");
    }
    kinds
}

/// Validate worker capacity, memory tier, and available memory bounds.
pub fn validate_capacity(
    max_concurrency: i32,
    active_jobs: i32,
    memory_tier: &str,
    available_memory_bytes: Option<i64>,
) -> Result<MemoryTier, DomainError> {
    if !(1..=MAX_WORKER_CONCURRENCY).contains(&max_concurrency)
        || active_jobs < 0
        || active_jobs > max_concurrency
    {
        return Err(DomainError::BadRequest(
            "invalid worker capacity or capabilities".into(),
        ));
    }
    let tier = MemoryTier::parse(memory_tier)
        .ok_or_else(|| DomainError::BadRequest("memory_tier must be 8g, 16g or 32g".into()))?;
    if available_memory_bytes.is_some_and(|bytes| bytes < 0) {
        return Err(DomainError::BadRequest(
            "invalid available memory capacity".into(),
        ));
    }
    Ok(tier)
}

/// Validate the capabilities field of one heartbeat against the Worker
/// protocol budget, then sanitize it for storage.
pub fn validate_heartbeat_capabilities(
    raw_json: &str,
) -> Result<ValidatedCapabilities, DomainError> {
    if raw_json.len() > MAX_CAPABILITIES_BYTES {
        return Err(DomainError::BadRequest(format!(
            "worker capabilities JSON exceeds {MAX_CAPABILITIES_BYTES} bytes"
        )));
    }
    validate_capabilities(raw_json)
}

/// Parse, validate, and sanitize worker capabilities JSON.
///
/// Strips server-owned `profile_inventory_at` so workers cannot forge authorization freshness,
/// validates `#274` `protocol_version`, `kinds`, `classes`, `reserve_short_slot`,
/// `memory_pressure.paused`, `profile`, and `selfcheck_sandbox`.
///
/// This also runs over persisted capabilities when a Worker claims a job, so
/// it deliberately does not apply the per-heartbeat byte budget: a completed
/// multi-page inventory can legitimately be larger than one heartbeat.
pub fn validate_capabilities(raw_json: &str) -> Result<ValidatedCapabilities, DomainError> {
    let parsed: Value = if raw_json.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_str(raw_json)
            .map_err(|_| DomainError::BadRequest("invalid worker capabilities JSON".into()))?
    };
    let mut obj = match parsed {
        Value::Object(map) => map,
        _ => {
            return Err(DomainError::BadRequest(
                "invalid worker capacity or capabilities".into(),
            ));
        }
    };

    // Never persist worker-supplied Host authorization freshness timestamps.
    obj.remove("profile_inventory_at");
    // Hardware is stored in its own column after whitelist sanitization.
    let hardware = obj.remove("hardware");
    // Never persist fields this Host does not understand. Without this bound,
    // a client could store an arbitrarily large unknown value in the row.
    obj.retain(|key, _| bounds::CAPABILITY_FIELDS.contains(&key.as_str()));

    let protocol_version = match obj.get("protocol_version") {
        None | Some(Value::Null) => None,
        Some(Value::Number(num)) => match num.as_u64() {
            Some(v) if v >= 1 => Some(v),
            _ => {
                return Err(DomainError::BadRequest(
                    "invalid verifier protocol_version".into(),
                ));
            }
        },
        Some(_) => {
            return Err(DomainError::BadRequest(
                "invalid verifier protocol_version".into(),
            ));
        }
    };

    if let Some(sandbox) = obj.get("selfcheck_sandbox") {
        match sandbox.as_str() {
            Some("none" | "bwrap" | "docker") => {}
            _ => {
                return Err(DomainError::BadRequest("invalid self-check sandbox".into()));
            }
        }
    }

    let declared_kinds = match obj.get("kinds") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) if items.len() <= bounds::MAX_ENUM_ITEMS => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(s) = item.as_str() else {
                    return Err(DomainError::BadRequest("invalid verifier kinds".into()));
                };
                if !KINDS.contains(&s) {
                    return Err(DomainError::BadRequest("invalid verifier kinds".into()));
                }
                if !out.iter().any(|k| k == s) {
                    out.push(s.to_string());
                }
            }
            if out.is_empty() {
                return Err(DomainError::BadRequest("invalid verifier kinds".into()));
            }
            Some(out)
        }
        Some(_) => {
            return Err(DomainError::BadRequest("invalid verifier kinds".into()));
        }
    };

    let declared_classes = match obj.get("classes") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) if items.len() <= bounds::MAX_ENUM_ITEMS => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(s) = item.as_str() else {
                    return Err(DomainError::BadRequest(
                        "invalid verifier job classes".into(),
                    ));
                };
                if !JOB_CLASSES.contains(&s) {
                    return Err(DomainError::BadRequest(
                        "invalid verifier job classes".into(),
                    ));
                }
                if !out.iter().any(|c| c == s) {
                    out.push(s.to_string());
                }
            }
            if out.is_empty() {
                return Err(DomainError::BadRequest(
                    "invalid verifier job classes".into(),
                ));
            }
            Some(out)
        }
        Some(_) => {
            return Err(DomainError::BadRequest(
                "invalid verifier job classes".into(),
            ));
        }
    };

    if let Some(reserve) = obj.get("reserve_short_slot") {
        if !reserve.is_boolean() {
            return Err(DomainError::BadRequest(
                "reserve_short_slot must be boolean".into(),
            ));
        }
    }

    let memory_pressure_paused = bounds::validate_memory_pressure(&obj)?;
    bounds::validate_capability_bounds(&obj)?;
    super::selfcheck::validate_wire(&obj)?;

    if let Some(profile) = obj.get("profile") {
        match profile.as_str() {
            Some("basic" | "heavy") => {}
            _ => {
                return Err(DomainError::BadRequest("invalid verifier profile".into()));
            }
        }
    }

    let only_own = obj
        .get("only_own")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // Match the Lean project bundled in deploy/verifier/Dockerfile. This is an
    // environment compatibility check, never a grant of verifier trust.
    let participant_shared_drafts =
        obj.get("participant_shared_drafts") == Some(&Value::Bool(true));
    if participant_shared_drafts
        && (only_own
            || obj.get("image_tier").and_then(Value::as_str) != Some("basic")
            || obj.get("build") != Some(&Value::Bool(false))
            || obj.get("mathlib_available") != Some(&Value::Bool(true))
            || obj.get("toolchain").and_then(Value::as_str) != Some("leanprover/lean4:v4.36.0")
            || obj.get("mathlib_rev").and_then(Value::as_str)
                != Some("fc4f59e577feb1a4956671bc04ac18aaaf8cd842"))
    {
        return Err(DomainError::BadRequest(
            "unsupported participant draft environment".into(),
        ));
    }
    let sanitized_json = serde_json::to_string(&Value::Object(obj))
        .map_err(|_| DomainError::Internal("failed to serialize capabilities".into()))?;

    Ok(ValidatedCapabilities {
        sanitized_json,
        protocol_version,
        declared_kinds,
        declared_classes,
        memory_pressure_paused,
        only_own,
        participant_shared_drafts,
        hardware,
    })
}

/// Validate each incoming inventory page before staging. A completed, stored inventory
/// can span many pages and therefore does not have this per-page entry limit.
pub(super) fn normalize_inventory_page(caps: &mut Map<String, Value>) -> Result<(), DomainError> {
    if let Some(raw) = caps.get("inventory_batch") {
        if raw.is_null() {
            caps.remove("inventory_batch");
        } else {
            let invalid = || DomainError::BadRequest("invalid verifier inventory batch".into());
            let batch = InventoryBatch::deserialize(raw).map_err(|_| invalid())?;
            if !batch.is_valid() {
                return Err(invalid());
            }
        }
    }

    for field in pm_domain::INVENTORY_FIELDS {
        let Some(value) = caps.get_mut(field) else {
            continue;
        };
        let invalid = || DomainError::BadRequest(format!("invalid verifier {field}"));
        let entries = value
            .as_array()
            .filter(|items| items.len() <= 16_384)
            .ok_or_else(invalid)?;
        let builds = field.ends_with("_builds");
        let mut names = Vec::with_capacity(entries.len());
        for entry in entries {
            let text = entry.as_str().ok_or_else(invalid)?;
            let name = if builds {
                let (name, digest) = text.split_once('@').ok_or_else(invalid)?;
                if digest.len() != 64
                    || !digest
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                {
                    return Err(invalid());
                }
                name
            } else {
                text
            };
            if !bounds::valid_module_name(name) {
                return Err(invalid());
            }
            if builds || (name != "Mathlib" && !name.starts_with("Mathlib.")) {
                names.push(text);
            }
        }
        names.sort_unstable();
        names.dedup();
        *value = serde_json::json!(names);
    }
    Ok(())
}

/// Validate claim kinds and job classes filters.
pub fn validate_claim_filters(kinds: &[String], classes: &[String]) -> Result<(), DomainError> {
    if kinds.iter().any(|k| !KINDS.contains(&k.as_str())) {
        return Err(DomainError::BadRequest("invalid job kinds".into()));
    }
    if classes.iter().any(|c| !JOB_CLASSES.contains(&c.as_str())) {
        return Err(DomainError::BadRequest("invalid job classes".into()));
    }
    Ok(())
}

/// Validate finite positive lease TTL bounds (1s..=86400s).
pub fn validate_lease_ttl(ttl: f64) -> Result<f64, DomainError> {
    if !ttl.is_finite() || ttl <= 0.0 || ttl > 86_400.0 {
        return Err(DomainError::BadRequest(
            "lease TTL must be finite and between 1 and 86400 seconds".into(),
        ));
    }
    Ok(ttl)
}

/// Validate operator cooldown duration & reason aligned with `verifier_pool.py::set_worker_cooldown`.
pub fn validate_cooldown_params(
    duration_seconds: Option<i64>,
    reason: &str,
) -> Result<String, DomainError> {
    if let Some(secs) = duration_seconds {
        if !(1..=86_400).contains(&secs) {
            return Err(DomainError::BadRequest(
                "cooldown duration must be 1 to 86400 seconds or null".into(),
            ));
        }
    }
    let trimmed = reason.trim();
    if trimmed.is_empty() || reason.len() > 240 || !reason.chars().all(|c| !c.is_control()) {
        return Err(DomainError::BadRequest(
            "cooldown reason must be 1 to 240 printable characters".into(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Return all memory tiers at or below `worker_tier` (e.g. `16g` worker can claim `8g` and `16g`).
pub fn eligible_memory_tiers(worker_tier: MemoryTier) -> Vec<String> {
    [MemoryTier::Tier8g, MemoryTier::Tier16g, MemoryTier::Tier32g]
        .into_iter()
        .filter(|tier| tier.rank() <= worker_tier.rank())
        .map(|tier| tier.as_str().to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn capabilities_drop_unknown_top_level_fields() {
        let caps = validate_capabilities(
            r#"{"protocol_version":2,"kinds":["L1"],"unknown_blob":{"nested":["drop"]}}"#,
        )
        .expect("valid capabilities");

        let stored: Value = serde_json::from_str(&caps.sanitized_json).expect("sanitized JSON");
        assert_eq!(stored["protocol_version"], json!(2));
        assert_eq!(stored["kinds"], json!(["L1"]));
        assert!(stored.get("unknown_blob").is_none());
    }

    #[test]
    fn capabilities_at_protocol_limit_are_accepted_and_larger_are_rejected() {
        let prefix = r#"{"protocol_version":2,"unknown_blob":""#;
        let suffix = r#""}"#;
        let padding = MAX_CAPABILITIES_BYTES - prefix.len() - suffix.len();
        let raw = format!("{prefix}{}{suffix}", "a".repeat(padding));
        assert_eq!(raw.len(), MAX_CAPABILITIES_BYTES);
        validate_heartbeat_capabilities(&raw).expect("the documented protocol limit is inclusive");

        let too_large = format!("{raw} ");
        assert!(matches!(
            validate_heartbeat_capabilities(&too_large),
            Err(DomainError::BadRequest(message)) if message.contains("exceeds")
        ));
        validate_capabilities(&too_large)
            .expect("the heartbeat budget does not apply to persisted merged inventories");
    }

    #[test]
    fn capabilities_bound_known_strings_nested_objects_and_arrays() {
        let oversized_toolchain = json!({
            "protocol_version": 2,
            "toolchain": "a".repeat(6 * 1024 * 1024),
        })
        .to_string();
        assert!(matches!(
            validate_capabilities(&oversized_toolchain),
            Err(DomainError::BadRequest(message)) if message.contains("toolchain")
        ));

        let bounded = [
            json!({"mathlib_rev": "f".repeat(257)}),
            json!({"selfcheck_l2_toolchain": "a".repeat(257)}),
            json!({"selfcheck_l2_mathlib_rev": "f".repeat(257)}),
            json!({"local_environment_id": format!("sha256:{}", "A".repeat(64))}),
            json!({"modules_baseline_id": "a".repeat(129)}),
            json!({"l2_modules_baseline_id": "bad baseline"}),
            json!({"worker_build_version": "v".repeat(65)}),
            json!({"image_tier": "other"}),
            json!({"self_update": "yes"}),
            json!({"memory_pressure": {"paused": false, "unknown": "drop"}}),
            json!({"memory_pressure": {"paused": false, "available_bytes": -1}}),
            json!({"memory_pressure": {"paused": "no"}}),
            json!({"overlay_profiles": {"OTHER": "profile"}}),
            json!({"overlay_profiles": {"L1": "p".repeat(257)}}),
            json!({
                "cached_overlays": vec![format!("Valid.Name@{}", "a".repeat(64)); 257]
            }),
            json!({"cached_overlays": ["not-a-build-ref"]}),
            json!({"overlay_profiles": [], "cached_overlays": "x"}),
            json!({"modules": ["Bad..Name"]}),
            json!({"modules": [format!("A{}", "b".repeat(512))]}),
            json!({"kinds": vec!["L1"; bounds::MAX_ENUM_ITEMS + 1]}),
            json!({"classes": vec!["SHORT"; bounds::MAX_ENUM_ITEMS + 1]}),
            json!({"inventory_batch": {"id": "a".repeat(32), "index": 0, "total": 257}}),
            json!({"inventory_digest": "sha256:short"}),
        ];
        for caps in bounded {
            let raw = caps.to_string();
            assert!(
                validate_capabilities(&raw).is_err(),
                "capabilities must be rejected: {raw}"
            );
        }

        let profile = r#"["leanprover/lean4:v4.36.0","fc4f59e577feb1a4956671bc04ac18aaaf8cd842"]"#;
        let valid_nested = json!({
            "protocol_version": 2,
            "toolchain": "leanprover/lean4:v4.36.0",
            "mathlib_rev": "fc4f59e577feb1a4956671bc04ac18aaaf8cd842",
            "local_environment_id": format!("sha256:{}", "ab".repeat(32)),
            "modules_baseline_id": "a".repeat(64),
            "memory_pressure": {
                "available_bytes": 42,
                "total_bytes": null,
                "cgroup_remaining_bytes": null,
                "cgroup_oom_kill": 0,
                "paused": true,
                "recovery_samples": 1
            },
            "overlay_profiles": {
                "L1": profile,
                "AXIOMS": profile,
                "L2": r#"["leanprover/lean4:v4.36.0",null]"#
            },
            "cached_overlays": [format!("Mathlib.Data@{}", "ab".repeat(32))],
            "selfcheck": {"interval_seconds": 60, "result": null},
            "selfcheck_instance": "cd".repeat(16)
        });
        let validated = validate_capabilities(&valid_nested.to_string())
            .expect("field-bounded capabilities remain valid");
        assert!(validated.memory_pressure_paused);
    }
}
