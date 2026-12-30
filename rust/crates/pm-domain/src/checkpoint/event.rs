use super::redaction::{is_sensitive_key, sanitize_json_value};
use super::{redact_checkpoint_text, CheckpointEvent, CheckpointOutcome, CHECKPOINT_SCHEMA};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

impl CheckpointEvent {
    pub fn new(
        layer: impl Into<String>,
        flow: impl Into<String>,
        stage: impl Into<String>,
    ) -> Self {
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        Self {
            schema: CHECKPOINT_SCHEMA.to_string(),
            ts_ms,
            service: "pm-host".to_string(),
            layer: layer.into(),
            flow: flow.into(),
            stage: stage.into(),
            outcome: CheckpointOutcome::Ok,
            elapsed_ms: 0.0,
            slow: false,
            request_id: None,
            task_id: None,
            node_id: None,
            lease_epoch: None,
            submission_id: None,
            job_id: None,
            worker_id: None,
            claim_id: None,
            outbox_key: None,
            member_id: None,
            before_state: None,
            after_state: None,
            pg_code: None,
            error_code: None,
            anomaly_flags: Vec::new(),
            detail: BTreeMap::new(),
        }
    }

    pub fn outcome(mut self, outcome: CheckpointOutcome) -> Self {
        self.outcome = outcome;
        self
    }

    pub fn elapsed_ms(mut self, elapsed_ms: f64) -> Self {
        self.elapsed_ms = if elapsed_ms.is_finite() && elapsed_ms >= 0.0 {
            (elapsed_ms * 100.0).round() / 100.0
        } else {
            0.0
        };
        self
    }

    pub fn request_id(mut self, val: impl Into<String>) -> Self {
        self.request_id = non_empty(val.into());
        self
    }

    pub fn task_id(mut self, val: Option<impl Into<String>>) -> Self {
        self.task_id = val.and_then(|v| non_empty(v.into()));
        self
    }

    pub fn node_id(mut self, val: Option<impl Into<String>>) -> Self {
        self.node_id = val.and_then(|v| non_empty(v.into()));
        self
    }

    pub fn lease_epoch(mut self, val: Option<i32>) -> Self {
        self.lease_epoch = val;
        self
    }

    pub fn submission_id(mut self, val: Option<impl Into<String>>) -> Self {
        self.submission_id = val.and_then(|v| non_empty(v.into()));
        self
    }

    pub fn job_id(mut self, val: Option<impl Into<String>>) -> Self {
        self.job_id = val.and_then(|v| non_empty(v.into()));
        self
    }

    pub fn worker_id(mut self, val: Option<impl Into<String>>) -> Self {
        self.worker_id = val.and_then(|v| non_empty(v.into()));
        self
    }

    pub fn claim_id(mut self, val: Option<impl Into<String>>) -> Self {
        self.claim_id = val.and_then(|v| non_empty(v.into()));
        self
    }

    pub fn member_id(mut self, val: Option<impl Into<String>>) -> Self {
        self.member_id = val.and_then(|v| non_empty(v.into()));
        self
    }

    pub fn transition(
        mut self,
        before: Option<impl Into<String>>,
        after: Option<impl Into<String>>,
    ) -> Self {
        self.before_state = before.and_then(|v| non_empty(v.into()));
        self.after_state = after.and_then(|v| non_empty(v.into()));
        self
    }

    pub fn pg_code(mut self, val: Option<impl Into<String>>) -> Self {
        self.pg_code = val.and_then(|v| non_empty(v.into()));
        self
    }

    pub fn error_code(mut self, val: Option<impl Into<String>>) -> Self {
        self.error_code = val.and_then(|v| non_empty(redact_checkpoint_text(&v.into())));
        self
    }

    pub fn anomaly(mut self, flag: impl Into<String>) -> Self {
        let f = flag.into();
        if !f.is_empty() && !self.anomaly_flags.iter().any(|existing| existing == &f) {
            self.anomaly_flags.push(f);
        }
        self
    }

    pub fn anomaly_if(self, cond: bool, flag: impl Into<String>) -> Self {
        if cond {
            self.anomaly(flag)
        } else {
            self
        }
    }

    pub fn detail_kv(mut self, key: impl Into<String>, value: Value) -> Self {
        let key_str = key.into();
        let sanitized = if is_sensitive_key(&key_str) {
            Value::String("<REDACTED>".to_string())
        } else {
            sanitize_json_value(value)
        };
        self.detail.insert(key_str, sanitized);
        self
    }

    /// Serializes this checkpoint event into a single-line JSON string.
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| {
            format!(
                "{{\"schema\":\"{CHECKPOINT_SCHEMA}\",\"stage\":\"{}\",\"outcome\":\"error\",\"error_code\":\"checkpoint_serialize_failed\"}}",
                self.stage
            )
        })
    }
}

fn non_empty(value: String) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}
