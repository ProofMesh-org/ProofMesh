//! Field-level bounds, allowlists, and nested object validation for verifier
//! worker `capabilities` payloads (#941, #798).

use pm_domain::{DomainError, InventoryBatch};
use serde::Deserialize;
use serde_json::{Map, Value};

/// Mirrors the Worker's per-heartbeat payload budget (`MAX_HEARTBEAT_BYTES`
/// in `proofmesh/worker.py`). A conforming Worker cannot send a larger
/// `capabilities` object, even before the outer heartbeat fields are added.
pub const MAX_CAPABILITIES_BYTES: usize = 8 * 1024 * 1024;

/// Worker inventory metadata (`toolchain`, `mathlib_rev`) is bounded text on
/// the wire; the Python and Rust Workers both reject anything beyond 256
/// characters. Keep the same ceiling here so a capability string can never
/// dominate persistence or the self-check challenge.
const MAX_METADATA_TEXT_CHARS: usize = 256;
const MAX_IDENTIFIER_BYTES: usize = 128;
const MAX_BUILD_VERSION_CHARS: usize = 64;
pub(super) const MAX_ENUM_ITEMS: usize = 16;
const MAX_OVERLAY_PROFILE_BYTES: usize = 256;
const MAX_CACHED_OVERLAYS: usize = 256;
const MAX_CACHED_OVERLAY_NAME_BYTES: usize = 256;
const MAX_MODULE_NAME_BYTES: usize = 512;
const MAX_INVENTORY_ITEMS: usize = 16_384 * pm_domain::MAX_INVENTORY_PARTS as usize;

const BOOLEAN_CAPABILITY_FIELDS: [&str; 10] = [
    "build",
    "certificate_overlays",
    "mathlib_available",
    "mock_static_imports",
    "only_own",
    "participant_shared_drafts",
    "reserve_short_slot",
    "self_update",
    "selfcheck_certificate",
    "selfcheck_l2_mathlib_available",
];

const MEMORY_PRESSURE_FIELDS: [&str; 6] = [
    "available_bytes",
    "total_bytes",
    "cgroup_remaining_bytes",
    "cgroup_oom_kill",
    "paused",
    "recovery_samples",
];

const OVERLAY_PROFILE_KINDS: [&str; 3] = ["L1", "AXIOMS", "L2"];

/// Top-level capability fields understood by this Host. Unknown fields are
/// dropped before persistence instead of being copied into the worker row.
pub(super) const CAPABILITY_FIELDS: &[&str] = &[
    "build",
    "cached_overlays",
    "certificate_module_builds",
    "certificate_modules",
    "certificate_overlays",
    "classes",
    "image_tier",
    "inventory_batch",
    "inventory_digest",
    "kinds",
    "l2_module_builds",
    "l2_modules",
    "l2_modules_baseline_id",
    "local_environment_id",
    "mathlib_available",
    "mathlib_rev",
    "memory_pressure",
    "mock_static_imports",
    "module_builds",
    "modules",
    "modules_baseline_id",
    "only_own",
    "overlay_profiles",
    "participant_shared_drafts",
    "profile",
    "protocol_version",
    "reserve_short_slot",
    "self_update",
    "selfcheck",
    "selfcheck_certificate",
    "selfcheck_instance",
    "selfcheck_l2_mathlib_available",
    "selfcheck_l2_mathlib_rev",
    "selfcheck_l2_toolchain",
    "selfcheck_running",
    "selfcheck_sandbox",
    "selfcheck_start",
    "toolchain",
    "worker_build_version",
];

fn lower_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_metadata_text(value: &str, max_chars: usize) -> bool {
    value.chars().count() <= max_chars && !value.chars().any(char::is_control)
}

fn valid_identifier(value: &str, max_bytes: usize) -> bool {
    value.len() <= max_bytes
        && value
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

fn valid_environment_id(value: &str) -> bool {
    value
        .strip_prefix("sha256:")
        .is_some_and(|digest| lower_hex(digest, 64))
}

pub(super) fn valid_module_name(name: &str) -> bool {
    name.len() <= MAX_MODULE_NAME_BYTES
        && name.split('.').all(|part| {
            let mut bytes = part.bytes();
            bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
                && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
}

fn valid_build_reference(text: &str, max_name_bytes: usize) -> bool {
    text.split_once('@').is_some_and(|(name, digest)| {
        lower_hex(digest, 64) && valid_module_name(name) && name.len() <= max_name_bytes
    })
}

pub(super) fn validate_memory_pressure(obj: &Map<String, Value>) -> Result<bool, DomainError> {
    let invalid = || DomainError::BadRequest("invalid verifier memory pressure".into());
    let Some(value) = obj.get("memory_pressure") else {
        return Ok(false);
    };
    if value.is_null() {
        return Ok(false);
    }
    let Some(pressure) = value.as_object() else {
        return Err(invalid());
    };
    if pressure
        .keys()
        .any(|key| !MEMORY_PRESSURE_FIELDS.contains(&key.as_str()))
    {
        return Err(invalid());
    }
    let Some(Value::Bool(paused)) = pressure.get("paused") else {
        return Err(invalid());
    };
    for field in [
        "available_bytes",
        "total_bytes",
        "cgroup_remaining_bytes",
        "cgroup_oom_kill",
    ] {
        if let Some(value) = pressure.get(field) {
            if !value.is_null() && value.as_u64().is_none() {
                return Err(invalid());
            }
        }
    }
    if pressure
        .get("recovery_samples")
        .is_some_and(|value| value.as_u64().is_none())
    {
        return Err(invalid());
    }
    Ok(*paused)
}

pub(super) fn validate_capability_bounds(obj: &Map<String, Value>) -> Result<(), DomainError> {
    for &field in &BOOLEAN_CAPABILITY_FIELDS {
        if let Some(value) = obj.get(field) {
            if !(value.is_null() || value.is_boolean()) {
                return Err(DomainError::BadRequest(format!("invalid verifier {field}")));
            }
        }
    }
    if let Some(value) = obj.get("image_tier") {
        if !value.is_null() && !matches!(value.as_str(), Some("basic" | "heavy")) {
            return Err(DomainError::BadRequest(
                "invalid verifier image_tier".into(),
            ));
        }
    }
    for field in [
        "toolchain",
        "mathlib_rev",
        "selfcheck_l2_toolchain",
        "selfcheck_l2_mathlib_rev",
    ] {
        if let Some(value) = obj.get(field) {
            if !value.is_null()
                && !value
                    .as_str()
                    .is_some_and(|text| valid_metadata_text(text, MAX_METADATA_TEXT_CHARS))
            {
                return Err(DomainError::BadRequest(format!("invalid verifier {field}")));
            }
        }
    }
    if let Some(value) = obj.get("local_environment_id") {
        if !value.is_null() && !value.as_str().is_some_and(valid_environment_id) {
            return Err(DomainError::BadRequest(
                "invalid verifier local_environment_id".into(),
            ));
        }
    }
    for field in ["modules_baseline_id", "l2_modules_baseline_id"] {
        if let Some(value) = obj.get(field) {
            if !value.is_null()
                && !value
                    .as_str()
                    .is_some_and(|text| valid_identifier(text, MAX_IDENTIFIER_BYTES))
            {
                return Err(DomainError::BadRequest(format!("invalid verifier {field}")));
            }
        }
    }
    if let Some(value) = obj.get("worker_build_version") {
        if !value.is_null()
            && !value
                .as_str()
                .is_some_and(|text| valid_metadata_text(text, MAX_BUILD_VERSION_CHARS))
        {
            return Err(DomainError::BadRequest(
                "invalid verifier worker_build_version".into(),
            ));
        }
    }
    if let Some(value) = obj.get("selfcheck_instance") {
        if !value.is_null() && !value.as_str().is_some_and(|id| lower_hex(id, 32)) {
            return Err(DomainError::BadRequest(
                "invalid verifier self-check instance".into(),
            ));
        }
    }
    if let Some(value) = obj.get("selfcheck_running") {
        if !value.is_null() && !value.as_str().is_some_and(|id| lower_hex(id, 32)) {
            return Err(DomainError::BadRequest(
                "invalid verifier self-check running".into(),
            ));
        }
    }
    if let Some(value) = obj.get("overlay_profiles") {
        if !value.is_null() {
            let Some(profiles) = value.as_object() else {
                return Err(DomainError::BadRequest(
                    "invalid verifier overlay_profiles".into(),
                ));
            };
            if profiles.len() > OVERLAY_PROFILE_KINDS.len()
                || profiles
                    .keys()
                    .any(|kind| !OVERLAY_PROFILE_KINDS.contains(&kind.as_str()))
            {
                return Err(DomainError::BadRequest(
                    "invalid verifier overlay_profiles".into(),
                ));
            }
            for profile in profiles.values() {
                if !profile.as_str().is_some_and(|text| {
                    text.len() <= MAX_OVERLAY_PROFILE_BYTES && !text.chars().any(char::is_control)
                }) {
                    return Err(DomainError::BadRequest(
                        "invalid verifier overlay_profiles".into(),
                    ));
                }
            }
        }
    }
    if let Some(value) = obj.get("cached_overlays") {
        if !value.is_null() {
            let Some(entries) = value
                .as_array()
                .filter(|entries| entries.len() <= MAX_CACHED_OVERLAYS)
            else {
                return Err(DomainError::BadRequest(
                    "invalid verifier cached_overlays".into(),
                ));
            };
            if entries.iter().any(|entry| {
                !entry
                    .as_str()
                    .is_some_and(|text| valid_build_reference(text, MAX_CACHED_OVERLAY_NAME_BYTES))
            }) {
                return Err(DomainError::BadRequest(
                    "invalid verifier cached_overlays".into(),
                ));
            }
        }
    }
    if let Some(value) = obj.get("inventory_batch") {
        if !value.is_null() {
            let batch = InventoryBatch::deserialize(value)
                .map_err(|_| DomainError::BadRequest("invalid verifier inventory batch".into()))?;
            if !batch.is_valid() {
                return Err(DomainError::BadRequest(
                    "invalid verifier inventory batch".into(),
                ));
            }
        }
    }
    if let Some(value) = obj.get("inventory_digest") {
        if !value.is_null() && !value.as_str().is_some_and(valid_environment_id) {
            return Err(DomainError::BadRequest(
                "invalid verifier inventory digest".into(),
            ));
        }
    }
    for field in pm_domain::INVENTORY_FIELDS {
        let Some(value) = obj.get(field) else {
            continue;
        };
        let invalid = || DomainError::BadRequest(format!("invalid verifier {field}"));
        let entries = value
            .as_array()
            .filter(|entries| entries.len() <= MAX_INVENTORY_ITEMS)
            .ok_or_else(invalid)?;
        let builds = field.ends_with("_builds");
        for entry in entries {
            let text = entry.as_str().ok_or_else(invalid)?;
            if builds {
                if !valid_build_reference(text, MAX_MODULE_NAME_BYTES) {
                    return Err(invalid());
                }
            } else if !valid_module_name(text) {
                return Err(invalid());
            }
        }
    }
    Ok(())
}
