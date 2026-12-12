//! Pure focus policy rules from `proofmesh/goldbach_policy.py`. The caller owns
//! the settings read and any subsequent version-checked write.

use crate::{
    is_goldbach_gap_id, DomainError, GoldbachPolicySnapshot, GoldbachPolicyValue,
    RuntimeSettingRecord,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub const DEFAULT_FOCUS_LIMIT: i32 = 3;

impl Default for GoldbachPolicyValue {
    fn default() -> Self {
        Self {
            enabled: true,
            focus_limit: DEFAULT_FOCUS_LIMIT,
            mode: "auto".into(),
            task_ids: Vec::new(),
        }
    }
}

/// Build the legacy snapshot from one consistent set of runtime settings.
/// A partial saved policy overlays the defaults, even if the pool has changed.
/// Use [`DEFAULT_FOCUS_LIMIT`] for edits or the gateway's configured limit for sync.
pub fn snapshot(
    settings: &BTreeMap<String, RuntimeSettingRecord>,
    default_limit: i32,
) -> Result<GoldbachPolicySnapshot, DomainError> {
    let read = |name: &str, fallback: Value| {
        let Some(row) = settings.get(name) else {
            return Ok((fallback, 0));
        };
        serde_json::from_str(&row.value_json)
            .map(|value| (value, row.version))
            .map_err(|e| DomainError::Internal(format!("corrupt {name} JSON: {e}")))
    };
    let (pool, pool_version) = read("pool", Value::Null)?;
    let registered = !pool.is_null();
    // An empty object registers a pool but still uses the fallback limit.
    let empty_pool = pool.as_object().is_some_and(|p| p.is_empty());
    let (focus_limit, candidates) = if !registered || empty_pool {
        (default_limit, Vec::new())
    } else {
        let limit = i32::deserialize(&pool["focus_limit"])
            .map_err(|_| DomainError::Internal("invalid pool focus_limit".into()))?;
        let ids = Vec::<String>::deserialize(&pool["ids"])
            .map_err(|_| DomainError::Internal("invalid pool ids".into()))?;
        (limit, ids)
    };
    let default = GoldbachPolicyValue {
        focus_limit,
        ..GoldbachPolicyValue::default()
    };
    let (saved, version) = read("policy", json!({}))?;
    let Value::Object(saved) = saved else {
        return Err(DomainError::Internal("invalid policy document".into()));
    };
    let overridden = !saved.is_empty();
    let value = if overridden {
        let mut merged = json!(default);
        for (key, value) in saved {
            merged[key] = value;
        }
        serde_json::from_value(merged)
            .map_err(|e| DomainError::Internal(format!("invalid policy document: {e}")))?
    } else {
        default.clone()
    };
    Ok(GoldbachPolicySnapshot {
        editable: true,
        version,
        pool_version,
        registered,
        candidates,
        default,
        value,
        overridden,
    })
}

/// Validate the complete incoming JSON document before any unknown fields
/// can be discarded by deserializing it into the planner DTO.
pub fn validate_policy(
    current: &GoldbachPolicySnapshot,
    value: &Value,
) -> Result<GoldbachPolicyValue, DomainError> {
    const FIELDS: [&str; 4] = ["enabled", "focus_limit", "mode", "task_ids"];
    if !value.as_object().is_some_and(|obj| {
        obj.len() == FIELDS.len() && FIELDS.iter().all(|key| obj.contains_key(*key))
    }) {
        return Err(DomainError::BadRequest("请提供完整的攻关配置".into()));
    }
    let (Some(enabled), Some(mode @ ("auto" | "manual"))) =
        (value["enabled"].as_bool(), value["mode"].as_str())
    else {
        return Err(DomainError::BadRequest("无效的攻关开关或选题方式".into()));
    };
    let Some(focus_limit @ 1..=100) = value["focus_limit"].as_i64() else {
        return Err(DomainError::BadRequest(
            "同时攻关题数应为 1 到 100 的整数".into(),
        ));
    };
    let invalid_ids = || DomainError::BadRequest("请填写不重复的候选题号".into());
    let task_ids = Vec::<String>::deserialize(&value["task_ids"]).map_err(|_| invalid_ids())?;
    let mut remaining: BTreeSet<_> = task_ids.iter().collect();
    if remaining.len() != task_ids.len() {
        return Err(invalid_ids());
    }
    if current.registered {
        // Previously selected IDs may survive a pool refresh. Keep the input order.
        for id in current.value.task_ids.iter().chain(&current.candidates) {
            if remaining.is_empty() {
                break;
            }
            remaining.remove(id);
        }
        if !remaining.is_empty() {
            return Err(DomainError::BadRequest(
                "请选择候选池内的题号，每题只填一次".into(),
            ));
        }
    } else if task_ids.iter().any(|id| !is_goldbach_gap_id(id)) {
        return Err(DomainError::BadRequest("请填写有效的 Goldbach 题号".into()));
    }
    if enabled && mode == "manual" && task_ids.is_empty() {
        return Err(DomainError::BadRequest(
            "启用手动选题时请至少选择一道题".into(),
        ));
    }
    Ok(GoldbachPolicyValue {
        enabled,
        focus_limit: focus_limit as i32,
        mode: mode.into(),
        task_ids,
    })
}

/// The policy document to save and the effective value to report can differ on reset.
#[derive(Debug, PartialEq, Eq)]
pub struct PolicyUpdate {
    pub changes: Value,
    pub value: GoldbachPolicyValue,
}

impl PolicyUpdate {
    pub fn response(&self) -> Value {
        json!({"key": "goldbach_focus", "value": self.value})
    }
}

/// Check the caller's view before validating the replacement, including resets.
pub fn validate_update(
    current: &GoldbachPolicySnapshot,
    expected: &GoldbachPolicyValue,
    expected_version: Option<i64>,
    value: &Value,
) -> Result<PolicyUpdate, DomainError> {
    if expected != &current.value || expected_version.is_some_and(|v| v != current.version) {
        return Err(DomainError::Conflict(
            "攻关配置已更新，请重新载入后再保存".into(),
        ));
    }
    if value.is_null() {
        return Ok(PolicyUpdate {
            changes: json!({}),
            value: current.default.clone(),
        });
    }
    Ok(PolicyUpdate {
        value: validate_policy(current, value)?,
        changes: value.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Legacy cases use goldbach_policy._snapshot and update results from
    // synthetic rows and a capture-only save_setting.
    fn row(name: &str, version: i64, doc: Value) -> (String, RuntimeSettingRecord) {
        (
            name.into(),
            RuntimeSettingRecord {
                name: name.into(),
                value_json: doc.to_string(),
                version,
            },
        )
    }

    fn registered() -> GoldbachPolicySnapshot {
        let rows = BTreeMap::from([
            row(
                "pool",
                5,
                json!({"focus_limit":7, "ids":["L-demo-b", "fixture"]}),
            ),
            row(
                "policy",
                11,
                json!({"mode":"manual", "task_ids":["retained"]}),
            ),
        ]);
        snapshot(&rows, DEFAULT_FOCUS_LIMIT).unwrap()
    }

    fn reject(current: &GoldbachPolicySnapshot, value: &Value, message: &str) {
        assert_eq!(
            validate_update(current, &current.value, None, value).unwrap_err(),
            DomainError::BadRequest(message.into()),
            "{value}"
        );
    }

    #[test]
    fn legacy_snapshot_defaults_and_partial_override() {
        let bare = snapshot(&BTreeMap::new(), DEFAULT_FOCUS_LIMIT).unwrap();
        let default = json!({"enabled":true, "focus_limit":3, "mode":"auto", "task_ids":[]});
        assert_eq!(bare.default, GoldbachPolicyValue::default());
        assert_eq!(
            json!(bare),
            json!({
                "editable":true, "version":0, "pool_version":0, "registered":false,
                "candidates":[], "default":default, "value":default, "overridden":false
            })
        );
        assert_eq!(
            json!(registered()),
            json!({
                "editable":true, "version":11, "pool_version":5, "registered":true,
                "candidates":["L-demo-b", "fixture"], "overridden":true,
                "default":{"enabled":true, "focus_limit":7, "mode":"auto", "task_ids":[]},
                "value":{"enabled":true, "focus_limit":7, "mode":"manual", "task_ids":["retained"]}
            })
        );
    }

    #[test]
    fn saved_limit_and_disabled_switch_do_not_change_the_default() {
        let rows = BTreeMap::from([
            row("pool", 2, Value::Null),
            row("policy", 8, json!({"enabled":false, "focus_limit":1})),
        ]);
        let current = snapshot(&rows, 9).unwrap();
        assert!(!current.registered && current.overridden);
        assert_eq!((current.pool_version, current.version), (2, 8));
        assert!(current.default.enabled);
        assert_eq!(current.default.focus_limit, 9);
        assert_eq!(
            json!(current.value),
            json!({"enabled":false, "focus_limit":1, "mode":"auto", "task_ids":[]})
        );
    }

    #[test]
    fn malformed_stored_settings_are_not_silently_replaced_with_defaults() {
        // The Rust snapshot can only represent typed policy and pool fields.
        for setting in [
            row("pool", 1, json!({"focus_limit":2})),
            row("pool", 1, json!({"focus_limit":2, "ids":[true]})),
            row("pool", 1, json!({"focus_limit":u64::MAX, "ids":[]})),
            row("policy", 1, json!([])),
            row("policy", 1, json!({"enabled":1})),
        ] {
            assert!(matches!(
                snapshot(&BTreeMap::from([setting]), DEFAULT_FOCUS_LIMIT),
                Err(DomainError::Internal(_))
            ));
        }
    }

    #[test]
    fn empty_pool_still_restricts_selection_and_empty_policy_keeps_its_version() {
        let rows = BTreeMap::from([row("pool", 4, json!({})), row("policy", 12, json!({}))]);
        let current = snapshot(&rows, 9).unwrap();
        assert!(current.registered && current.candidates.is_empty());
        assert_eq!((current.pool_version, current.version), (4, 12));
        assert!(!current.overridden);
        assert_eq!(current.value, current.default);
        assert_eq!(current.default.focus_limit, 9);
        let mut value = json!(current.value);
        value["task_ids"] = json!(["L-new"]);
        reject(&current, &value, "请选择候选池内的题号，每题只填一次");
    }

    #[test]
    fn explicit_default_is_an_override_but_null_clears_it() {
        let current = registered();
        let reset = validate_update(&current, &current.value, Some(11), &Value::Null).unwrap();
        assert_eq!(reset.changes, json!({}));
        assert_eq!(
            reset.response(),
            json!({"key":"goldbach_focus","value":{
                "enabled":true,"focus_limit":7,"mode":"auto","task_ids":[]
            }})
        );
        let default = json!(current.default);
        let explicit = validate_update(&current, &current.value, None, &default).unwrap();
        assert_eq!(explicit.changes, default);
        assert_eq!(explicit.response(), reset.response());
    }

    #[test]
    fn stale_value_or_policy_version_precedes_validation_and_reset() {
        let current = registered();
        for (expected, version, value) in [
            (&current.default, Some(11), Value::Null),
            (&current.default, None, json!({})),
            (&current.value, Some(5), json!({})),
        ] {
            assert_eq!(
                validate_update(&current, expected, version, &value).unwrap_err(),
                DomainError::Conflict("攻关配置已更新，请重新载入后再保存".into())
            );
        }
    }

    #[test]
    fn registered_pool_allows_retained_ids_and_preserves_order_beyond_limit() {
        let current = registered();
        let mut value = json!({
            "enabled":true, "mode":"manual", "focus_limit":1,
            "task_ids":["retained", "fixture", "L-demo-b"]
        });
        let update = validate_update(&current, &current.value, Some(11), &value).unwrap();
        assert_eq!(update.changes, value);
        assert_eq!(
            update.response(),
            json!({"key":"goldbach_focus", "value":value})
        );
        value["task_ids"] = json!(["retained", "L-other"]);
        reject(&current, &value, "请选择候选池内的题号，每题只填一次");
        value["task_ids"] = json!(["L-other", "L-other"]);
        reject(&current, &value, "请填写不重复的候选题号");
    }

    #[test]
    fn unregistered_ids_use_the_full_ascii_gap_pattern() {
        let current = snapshot(&BTreeMap::new(), DEFAULT_FOCUS_LIMIT).unwrap();
        let mut value = json!({
            "enabled":true, "mode":"auto", "focus_limit":100, "task_ids":["L-z9-a", "L-0"]
        });
        assert_eq!(json!(validate_policy(&current, &value).unwrap()), value);
        for id in [
            "", "l-x", "L-", "L-A", "L-é", "L-x--1", "L-x-", "L-a_b", "L-a\n",
        ] {
            value["task_ids"] = json!([id]);
            reject(&current, &value, "请填写有效的 Goldbach 题号");
        }
    }

    #[test]
    fn replacements_need_exact_keys_before_field_validation() {
        let current = registered();
        let mut extra = json!(current.value);
        extra["extra"] = json!(true);
        let mut wrong_key = extra.clone();
        wrong_key.as_object_mut().unwrap().remove("enabled");
        for value in [
            json!([]),
            json!(false),
            json!({}),
            json!({"mode":"bad"}),
            extra,
            wrong_key,
        ] {
            reject(&current, &value, "请提供完整的攻关配置");
        }
    }

    #[test]
    fn rejects_coercions_out_of_range_limits_and_malformed_id_lists() {
        let current = registered();
        let switch_error = "无效的攻关开关或选题方式";
        for (field, invalid, message) in [
            ("enabled", json!([1, "false", null]), switch_error),
            ("mode", json!(["Auto", "manual ", false]), switch_error),
            (
                "focus_limit",
                json!([true, "3", 1.0, -1, 0, 101, u64::MAX]),
                "同时攻关题数应为 1 到 100 的整数",
            ),
            (
                "task_ids",
                json!([
                    null,
                    "fixture",
                    ["fixture", 1],
                    [null],
                    ["fixture", "fixture"]
                ]),
                "请填写不重复的候选题号",
            ),
        ] {
            let mut value = json!(current.value);
            for item in invalid.as_array().unwrap() {
                value[field] = item.clone();
                reject(&current, &value, message);
            }
        }
    }

    #[test]
    fn only_enabled_manual_mode_requires_a_selection() {
        let current = registered();
        let mut value = json!(current.default);
        value["mode"] = json!("manual");
        reject(&current, &value, "启用手动选题时请至少选择一道题");
        value["enabled"] = json!(false);
        assert_eq!(json!(validate_policy(&current, &value).unwrap()), value);
    }
}
