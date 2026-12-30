use super::{id, json_ok, BenchManifest};
use serde_json::Value;
use std::collections::BTreeSet;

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

    pub(super) fn valid_for(&self, bench: &str) -> bool {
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
