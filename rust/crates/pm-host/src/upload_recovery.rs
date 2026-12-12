//! Operator-only local recovery. No network calls other than PostgreSQL.
use pm_data::{
    goldbach_receipt::{preview, reconcile},
    PgPoolHandle,
};
use pm_domain::goldbach_receipt::{Observation, Recovery};
use serde_json::Value;
use std::{
    error::Error,
    io::{self, Read},
    time::{SystemTime, UNIX_EPOCH},
};

const USAGE: &str = "usage: pm-host --reconcile-upload [--apply] < evidence.json";
const LIMIT: u64 = 1024 * 1024;
fn input(reader: impl Read) -> Result<Value, &'static str> {
    let mut bytes = Vec::new();
    reader
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "cannot read evidence")?;
    if bytes.len() as u64 > LIMIT {
        return Err("evidence exceeds 1 MiB");
    }
    let doc: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid evidence JSON")?;
    let fields = doc.as_object().ok_or(USAGE)?;
    if !doc["key"]
        .as_str()
        .is_some_and(|k| k.starts_with("submit:") && k.len() <= 256)
        || !(fields.len() == 1
            || (fields.len() == 3 && doc["status"].is_object() && doc["requested"].is_object()))
    {
        return Err(USAGE);
    }
    Ok(doc)
}
pub(super) async fn run(args: Vec<String>) -> Result<(), Box<dyn Error>> {
    let apply = match args.as_slice() {
        [] => false,
        [flag] if flag == "--apply" => true,
        _ => return Err(USAGE.into()),
    };
    let doc = input(io::stdin().lock())?;
    let key = doc["key"].as_str().ok_or(USAGE)?;
    let observed = doc.get("status").map(|status| Observation {
        status,
        requested: &doc["requested"],
    });
    let config = crate::migrate_cli::MigrationConfig::from_env()
        .map_err(|_| "invalid database configuration")?;
    let pool = PgPoolHandle::connect(&config.pool)
        .await
        .map_err(|_| "database unavailable")?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
    let result = if apply {
        reconcile(&pool, key, now, observed).await
    } else {
        preview(&pool, key, now, observed).await
    }
    .map_err(|_| "unable to reconcile upload; check evidence and database state")?;
    let state = match result {
        Recovery::Recorded if apply => "recorded",
        Recovery::Recorded => "would_record",
        Recovery::AlreadyRecorded => "already_recorded",
        Recovery::Unconfirmed => "unconfirmed",
        Recovery::DeadLetter => "dead_letter",
    };
    println!("{state}");
    if matches!(result, Recovery::Unconfirmed | Recovery::DeadLetter) {
        return Err("manual review required".into());
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn evidence_is_bounded_and_observations_must_be_paired() {
        for text in [
            r#"{}"#,
            r#"{"key":"claim:x"}"#,
            r#"{"key":"submit:x","status":{}}"#,
            r#"{"key":"submit:x","requested":{}}"#,
            r#"{"key":"submit:x","token":"private"}"#,
        ] {
            assert!(input(text.as_bytes()).is_err());
        }
        assert!(input(io::repeat(b' ')).is_err());
        assert!(input(br#"{"key":"submit:x"}"#.as_slice()).is_ok());
    }
}
