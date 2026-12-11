//! Whitelist sanitization for worker hardware samples (`#391`, S9/HW-1..4).
//!
//! Workers report a free-form `capabilities.hardware` object.  Only the fields
//! below are persisted; every other key is discarded.  A malformed sample is
//! dropped as a whole and must never make the heartbeat fail.

use serde_json::{json, Map, Value};

/// Largest tolerated clock skew for `collected_at` (seconds into the future).
pub const HARDWARE_MAX_CLOCK_SKEW_SECONDS: f64 = 300.0;

/// A sanitized hardware sample together with its sampling timestamp.
#[derive(Debug, Clone, PartialEq)]
pub struct SanitizedHardware {
    pub value: Value,
    pub collected_at: f64,
}

fn text(value: Option<&Value>, max_chars: usize) -> Option<String> {
    let raw = value?.as_str()?;
    if raw.contains('\0') {
        return None;
    }
    Some(raw.chars().take(max_chars).collect())
}

fn integer(value: Option<&Value>, min: i64, max: i64) -> Option<i64> {
    let parsed = value?.as_i64()?;
    (min..=max).contains(&parsed).then_some(parsed)
}

fn nullable_integer(value: Option<&Value>, min: i64, max: i64) -> Option<Option<i64>> {
    match value {
        None | Some(Value::Null) => Some(None),
        Some(_) => integer(value, min, max).map(Some),
    }
}

fn number(value: Option<&Value>) -> Option<f64> {
    let parsed = value?.as_f64()?;
    (parsed.is_finite() && parsed >= 0.0).then_some(parsed)
}

fn nullable_number(value: Option<&Value>) -> Option<Option<f64>> {
    match value {
        None | Some(Value::Null) => Some(None),
        Some(_) => number(value).map(Some),
    }
}

fn object(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value?.as_object()
}

/// Sanitize one worker hardware payload.
///
/// Returns `None` for any malformed or over-skewed sample.  The returned object
/// always has the complete whitelist shape; optional measurements are `null`.
pub fn sanitize_hardware(raw: &Value, now: f64) -> Option<SanitizedHardware> {
    if !now.is_finite() {
        return None;
    }
    let root = raw.as_object()?;

    let collected_at = number(root.get("collected_at"))?;
    if collected_at > now + HARDWARE_MAX_CLOCK_SKEW_SECONDS {
        return None;
    }
    if collected_at < 0.0 {
        return None;
    }

    let cpu = object(root.get("cpu"))?;
    let cpu_model = text(cpu.get("model"), 120)?;
    let cpu_arch = text(cpu.get("arch"), 32)?;
    let logical_cores = integer(cpu.get("logical_cores"), 1, 4096)?;
    let physical_cores = nullable_integer(cpu.get("physical_cores"), 0, 4096)?;
    let mhz = nullable_number(cpu.get("mhz"))?;

    let memory = object(root.get("memory"))?;
    let memory_total = integer(memory.get("total_bytes"), 0, i64::MAX)?;
    let memory_available = nullable_integer(memory.get("available_bytes"), 0, i64::MAX)?;

    let container = match root.get("container") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let record = value.as_object()?;
            Some(json!({
                "memory_max_bytes": nullable_integer(record.get("memory_max_bytes"), 0, i64::MAX)?,
                "cpu_quota": nullable_integer(record.get("cpu_quota"), 0, i64::MAX)?,
                "cpu_period": nullable_integer(record.get("cpu_period"), 0, i64::MAX)?,
                "pids_max": nullable_integer(record.get("pids_max"), 0, i64::MAX)?,
            }))
        }
    };

    let cpu_throttle = match root.get("cpu_throttle") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let record = value.as_object()?;
            Some(json!({
                "nr_throttled": integer(record.get("nr_throttled"), 0, i64::MAX)?,
                "throttled_usec": integer(record.get("throttled_usec"), 0, i64::MAX)?,
            }))
        }
    };

    let disk = object(root.get("disk"))?;
    let disk_total = integer(disk.get("total_bytes"), 0, i64::MAX)?;
    let disk_free = integer(disk.get("free_bytes"), 0, i64::MAX)?;

    let system = object(root.get("system"))?;
    let kernel = text(system.get("kernel"), 64)?;
    let os = text(system.get("os"), 120)?;

    Some(SanitizedHardware {
        value: json!({
            "collected_at": collected_at,
            "cpu": {
                "model": cpu_model,
                "arch": cpu_arch,
                "logical_cores": logical_cores,
                "physical_cores": physical_cores,
                "mhz": mhz,
            },
            "memory": {
                "total_bytes": memory_total,
                "available_bytes": memory_available,
            },
            "container": container,
            "cpu_throttle": cpu_throttle,
            "disk": {
                "total_bytes": disk_total,
                "free_bytes": disk_free,
            },
            "system": {
                "kernel": kernel,
                "os": os,
            },
        }),
        collected_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        json!({
            "collected_at": 1_000.0,
            "cpu": {
                "model": "Example CPU",
                "arch": "x86_64",
                "logical_cores": 16,
                "physical_cores": 8,
                "mhz": 3200.5,
                "vendor_secret": "discard"
            },
            "memory": {"total_bytes": 64_000_000_000u64, "available_bytes": 32_000_000_000u64},
            "container": {
                "memory_max_bytes": 16_000_000_000u64,
                "cpu_quota": 400_000,
                "cpu_period": 100_000,
                "pids_max": 4096
            },
            "cpu_throttle": {"nr_throttled": 3, "throttled_usec": 12345},
            "disk": {"total_bytes": 1_000_000_000_000u64, "free_bytes": 500_000_000_000u64},
            "system": {"kernel": "6.8.0", "os": "Linux"},
            "unknown": "discard"
        })
    }

    #[test]
    fn keeps_only_the_whitelist() {
        let out = sanitize_hardware(&sample(), 1_100.0).expect("valid sample");
        assert_eq!(out.collected_at, 1_000.0);
        assert_eq!(out.value["cpu"]["model"], "Example CPU");
        assert_eq!(out.value["memory"]["total_bytes"], 64_000_000_000u64);
        assert_eq!(
            out.value["container"]["memory_max_bytes"],
            16_000_000_000u64
        );
        assert!(out.value.get("unknown").is_none());
        assert!(out.value["cpu"].get("vendor_secret").is_none());
    }

    #[test]
    fn cgroup_v1_nulls_are_preserved() {
        let mut raw = sample();
        raw["container"] = Value::Null;
        raw["cpu_throttle"] = Value::Null;
        let out = sanitize_hardware(&raw, 1_100.0).expect("valid sample");
        assert!(out.value["container"].is_null());
        assert!(out.value["cpu_throttle"].is_null());
    }

    #[test]
    fn rejects_future_samples_beyond_tolerance() {
        assert!(sanitize_hardware(&sample(), 699.0).is_none());
        assert!(sanitize_hardware(&sample(), 700.0).is_some());
    }

    #[test]
    fn truncates_overlong_strings() {
        let mut raw = sample();
        raw["cpu"]["model"] = Value::String("x".repeat(500));
        raw["system"]["kernel"] = Value::String("k".repeat(500));
        let out = sanitize_hardware(&raw, 1_100.0).expect("valid sample");
        assert_eq!(
            out.value["cpu"]["model"].as_str().unwrap().chars().count(),
            120
        );
        assert_eq!(
            out.value["system"]["kernel"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            64
        );
    }

    #[test]
    fn malformed_required_fields_drop_the_whole_sample() {
        for mutate in [
            |raw: &mut Value| raw["collected_at"] = Value::String("soon".into()),
            |raw: &mut Value| raw["cpu"]["logical_cores"] = json!(0),
            |raw: &mut Value| raw["cpu"]["logical_cores"] = json!(4097),
            |raw: &mut Value| {
                raw["memory"].as_object_mut().unwrap().remove("total_bytes");
            },
            |raw: &mut Value| raw["disk"]["free_bytes"] = json!(-1),
            |raw: &mut Value| raw["system"]["os"] = json!(42),
            |raw: &mut Value| raw["cpu"]["model"] = json!("unsafe\0cpu"),
            |raw: &mut Value| raw["cpu"]["arch"] = json!("bad\0arch"),
            |raw: &mut Value| raw["system"]["kernel"] = json!("bad\0kernel"),
            |raw: &mut Value| raw["system"]["os"] = json!("bad\0os"),
            |raw: &mut Value| raw["cpu_throttle"] = json!({"nr_throttled": 1}),
        ] {
            let mut raw = sample();
            mutate(&mut raw);
            assert!(sanitize_hardware(&raw, 1_100.0).is_none());
        }
    }
}
