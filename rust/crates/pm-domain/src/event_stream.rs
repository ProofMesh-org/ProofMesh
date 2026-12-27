//! Offline telemetry boundary. Untrusted input is never serialized directly.
use crate::CHECKPOINT_SCHEMA;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const EVENT_SCHEMA: &str = "pm.event.v2";

const CORRELATION_FIELDS: [&str; 9] = [
    "trace_id",
    "request_id",
    "task_id",
    "job_id",
    "outbox_key",
    "worker_id",
    "node_id",
    "submission_id",
    "claim_id",
];
const MAX_LINE: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stream {
    Diagnostic,
    State,
    Metric,
}

/// Count failures without retaining the original line or parser errors.
#[derive(Debug, Default)]
pub struct Reader {
    pub unsupported: u64,
    pub malformed: u64,
}

/// A normalized row contains only approved fields. No raw payload escape hatch.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(transparent)]
pub struct Record(Value);

impl Record {
    pub fn fields(&self) -> &Value {
        &self.0
    }

    /// Seal a new producer record before it can reach either sink. The source
    /// supplies a stable per-occurrence key, never the delivery attempt or time.
    pub fn from_source(mut input: Value, producer_key: &str, stored_ms: u64) -> Option<Self> {
        if producer_key.trim().is_empty() || producer_key.len() > 256 {
            return None;
        }
        let id = event_id(input.get("service")?.as_str()?, producer_key);
        input["schema"] = json!(EVENT_SCHEMA);
        input["event_id"] = json!(id);
        input["stored_ms"] = json!(stored_ms);
        for key in CORRELATION_FIELDS {
            if let Some(value) = input.get_mut(key).filter(|v| !v.is_null()) {
                let text = value.as_str()?;
                if text.trim().is_empty() {
                    return None;
                }
                *value = json!(digest(text.as_bytes()));
            }
        }
        normalize(&input, false, None)
    }

    /// Stamp this normalized event at the local archive boundary without changing identity.
    pub fn with_stored_ms(mut self, stored_ms: u64) -> Self {
        self.0["stored_ms"] = stored_ms.into();
        self
    }

    /// Both local archive and external export use this serialization.
    pub fn json_line(&self) -> String {
        self.0.to_string()
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn hex_id(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| {
        s.len() == 64
            && s.bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    })
}

/// Persist the producer key with its business transition, before the first send.
/// A retry reuses the same key, including after a restart.
pub fn event_id(service: &str, producer_key: &str) -> String {
    digest(
        json!([EVENT_SCHEMA, service, producer_key])
            .to_string()
            .as_bytes(),
    )
}

impl Reader {
    /// Legacy input has no persistence clock. Pass the archive timestamp if known.
    pub fn read(&mut self, line: &[u8], archived_ms: Option<u64>) -> Option<Record> {
        let row = (line.len() <= MAX_LINE)
            .then(|| serde_json::from_slice::<Value>(line).ok())
            .flatten();
        let result = match row.as_ref().and_then(|v| v["schema"].as_str()) {
            Some(CHECKPOINT_SCHEMA) => normalize(row.as_ref()?, true, archived_ms),
            Some(EVENT_SCHEMA) => normalize(row.as_ref()?, false, None),
            Some(_) => {
                self.unsupported += 1;
                return None;
            }
            None => None,
        };
        if result.is_none() {
            self.malformed += 1;
        }
        result
    }
}

fn normalize(raw: &Value, legacy: bool, archived_ms: Option<u64>) -> Option<Record> {
    let service = raw["service"].as_str()?;
    if !matches!(
        service,
        "pm-host"
            | "pm-worker"
            | "pm-python-host"
            | "goldbach-gateway"
            | "goldbach-sync"
            | "goldbach-outbox"
    ) {
        return None;
    }
    let (stream, id, source, stored) = if legacy {
        (
            Stream::Diagnostic,
            digest(raw.to_string().as_bytes()),
            raw["ts_ms"].as_u64()?,
            archived_ms,
        )
    } else {
        let stored = match raw.get("stored_ms")? {
            Value::Null => None,
            n => Some(n.as_u64()?),
        };
        (
            serde_json::from_value(raw["stream"].clone()).ok()?,
            hex_id(&raw["event_id"])?.to_owned(),
            raw["source_ms"].as_u64()?,
            stored,
        )
    };
    let stage = match raw.get("stage") {
        Some(value) => value.as_str()?,
        None if legacy => "legacy.checkpoint",
        None => return None,
    };
    let stage = match stage {
        stage @ ("http.request.done" | "mcp.commit_proof.done")
            if service == "pm-host" && stream == Stream::Diagnostic =>
        {
            stage
        }
        stage @ ("host.accept"
        | "job.queued"
        | "worker.claim"
        | "worker.complete"
        | "job.completed"
        | "verification.result"
        | "job.verified"
        | "gateway.receipt"
        | "queue.depth"
        | "legacy.checkpoint") => stage,
        _ if legacy => "legacy.checkpoint",
        _ => return None,
    };
    let mut row = json!({"schema":EVENT_SCHEMA,"stream":stream,"service":service,"stage":stage,
        "event_id":id,"source_ms":source,"stored_ms":stored});
    for key in CORRELATION_FIELDS {
        if let Some(value) = raw.get(key).filter(|v| !v.is_null()) {
            row[key] = if legacy {
                let text = value.as_str()?;
                if text.is_empty() {
                    continue;
                }
                json!(digest(text.as_bytes()))
            } else {
                json!(hex_id(value)?)
            };
        }
    }
    if !legacy && !raw["detail"].is_object() {
        return None;
    }
    let mut detail = json!({});
    for field in ["attempt", "queue_depth", "duration_ms", "lease_epoch"] {
        if let Some(n) = raw["detail"][field].as_u64() {
            detail[field] = json!(n);
        }
    }
    if legacy {
        if let Some(epoch) = raw["lease_epoch"].as_u64() {
            detail["lease_epoch"] = json!(epoch);
        }
        if let Some(ms) = raw["elapsed_ms"].as_f64().filter(|n| *n >= 0.0) {
            detail["duration_ms"] = json!(ms.round() as u64);
        }
    }
    if let Some(
        state @ ("QUEUED" | "CLAIMED" | "VERIFIED" | "ACCEPTED" | "FAILED" | "DONE" | "EXPIRED"
        | "REJECTED" | "INCONCLUSIVE"),
    ) = raw["detail"]["state"].as_str()
    {
        detail["state"] = json!(state);
    }
    if stream == Stream::State && (detail["state"].is_null() || row["task_id"].is_null()) {
        return None;
    }
    if stream == Stream::Metric && detail["queue_depth"].is_null() {
        return None;
    }
    if let Some(
        outcome @ ("ok" | "conflict" | "timeout" | "deadlock" | "fallback" | "dropped" | "error"),
    ) = (if legacy {
        &raw["outcome"]
    } else {
        &raw["detail"]["outcome"]
    })
    .as_str()
    {
        detail["outcome"] = json!(outcome);
    }
    row["detail"] = detail;
    Some(Record(row))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_stage_is_compatible_only_for_v1() {
        let mut reader = Reader::default();
        let mut old = json!({
            "schema": CHECKPOINT_SCHEMA, "service": "pm-host", "ts_ms": 11,
            "outcome": "error", "elapsed_ms": 4.6
        });
        let record = reader.read(old.to_string().as_bytes(), None).unwrap();
        let row = record.fields();
        assert_eq!(row["stage"], "legacy.checkpoint");
        assert_eq!(row["source_ms"], 11);
        assert!(row["stored_ms"].is_null());
        assert_eq!(row["detail"], json!({"outcome": "error", "duration_ms": 5}));
        assert_eq!(
            reader.read(record.json_line().as_bytes(), None).unwrap(),
            record
        );
        assert_eq!(reader.malformed, 0);

        let mut v2 = row.clone();
        v2.as_object_mut().unwrap().remove("stage");
        assert!(reader.read(v2.to_string().as_bytes(), None).is_none());
        old["stage"] = json!(42);
        assert!(reader.read(old.to_string().as_bytes(), None).is_none());
        assert_eq!(reader.malformed, 2);
    }
}
