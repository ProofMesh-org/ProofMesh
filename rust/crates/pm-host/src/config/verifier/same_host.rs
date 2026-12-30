use super::nonempty;
use pm_service::verifier::{
    client::{is_safe_abs_path, is_valid_lean_toolchain},
    SameHostPlanConfig,
};
use std::path::PathBuf;

const DEFAULT_LEAN_TIMEOUT_SECS: u64 = 60;
const DEFAULT_LEAN_MEMORY_MB: u32 = 1024;

fn is_lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn parse_same_host_plans(
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<Option<SameHostPlanConfig>, String> {
    let plans_dir = nonempty(lookup, "PM_VERIFY_PLANS");
    let lean = nonempty(lookup, "PM_VERIFY_LEAN_BIN");
    let lake = nonempty(lookup, "PM_VERIFY_LAKE_BIN");
    let directory = nonempty(lookup, "PM_VERIFY_LEAN_DIR");
    let toolchain = nonempty(lookup, "PM_VERIFY_LEAN_TOOLCHAIN");
    let manifest_sha256 = nonempty(lookup, "PM_VERIFY_LAKE_MANIFEST_SHA256");
    let revision = nonempty(lookup, "PM_VERIFY_PROJECT_REVISION");
    let timeout_raw = nonempty(lookup, "PM_VERIFY_LEAN_TIMEOUT_SECS");
    let memory_raw = nonempty(lookup, "PM_VERIFY_LEAN_MEMORY_MB");

    let any = [
        &plans_dir,
        &lean,
        &lake,
        &directory,
        &toolchain,
        &manifest_sha256,
        &revision,
        &timeout_raw,
        &memory_raw,
    ]
    .iter()
    .any(|v| v.is_some());
    if !any {
        return Ok(None);
    }

    let plans_dir = PathBuf::from(
        plans_dir
            .ok_or_else(|| "PM_VERIFY_PLANS is required for same-host plan mode".to_owned())?,
    );
    let lean = PathBuf::from(
        lean.ok_or_else(|| "PM_VERIFY_LEAN_BIN is required with PM_VERIFY_PLANS".to_owned())?,
    );
    let lake = lake.map(PathBuf::from);
    let directory = PathBuf::from(
        directory
            .ok_or_else(|| "PM_VERIFY_LEAN_DIR is required with PM_VERIFY_PLANS".to_owned())?,
    );
    let toolchain = toolchain
        .ok_or_else(|| "PM_VERIFY_LEAN_TOOLCHAIN is required with PM_VERIFY_PLANS".to_owned())?;
    let manifest_sha256 = manifest_sha256.ok_or_else(|| {
        "PM_VERIFY_LAKE_MANIFEST_SHA256 is required with PM_VERIFY_PLANS".to_owned()
    })?;
    let revision = revision
        .ok_or_else(|| "PM_VERIFY_PROJECT_REVISION is required with PM_VERIFY_PLANS".to_owned())?;

    if !is_safe_abs_path(&plans_dir)
        || !is_safe_abs_path(&lean)
        || !is_safe_abs_path(&directory)
        || !lake.as_deref().is_none_or(is_safe_abs_path)
    {
        return Err("same-host PM_VERIFY_* paths must be absolute without '..'".into());
    }
    if !is_valid_lean_toolchain(&toolchain) {
        return Err(
            "PM_VERIFY_LEAN_TOOLCHAIN must match leanprover/lean4:v<major>.<minor>.<patch>[-rc<n>]"
                .into(),
        );
    }
    if !is_lower_hex(&manifest_sha256, 64) {
        return Err("PM_VERIFY_LAKE_MANIFEST_SHA256 must be 64 lowercase hex characters".into());
    }
    if !is_lower_hex(&revision, 40) {
        return Err("PM_VERIFY_PROJECT_REVISION must be 40 lowercase hex characters".into());
    }

    let timeout_secs = match timeout_raw {
        Some(raw) => raw
            .parse::<u64>()
            .map_err(|_| format!("invalid PM_VERIFY_LEAN_TIMEOUT_SECS {raw:?}"))?,
        None => DEFAULT_LEAN_TIMEOUT_SECS,
    };
    if !(1..=600).contains(&timeout_secs) {
        return Err("PM_VERIFY_LEAN_TIMEOUT_SECS must be between 1 and 600".into());
    }

    let memory_mb = match memory_raw {
        Some(raw) => raw
            .parse::<u32>()
            .map_err(|_| format!("invalid PM_VERIFY_LEAN_MEMORY_MB {raw:?}"))?,
        None => DEFAULT_LEAN_MEMORY_MB,
    };
    if !(256..=32_768).contains(&memory_mb) {
        return Err("PM_VERIFY_LEAN_MEMORY_MB must be between 256 and 32768".into());
    }

    Ok(Some(SameHostPlanConfig {
        plans_dir,
        lean,
        lake,
        directory,
        revision,
        toolchain,
        manifest_sha256,
        timeout_secs,
        memory_mb,
    }))
}
