//! Local recovery. Only an explicit status command can query the upstream.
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
    let (args, apply) = match args.split_last() {
        Some((flag, rest)) if flag == "--apply" => (rest, true),
        _ => (args.as_slice(), false),
    };
    let tool = match args {
        [] => None::<(std::path::PathBuf, std::path::PathBuf)>,
        #[cfg(unix)]
        [flag, cli, checkout]
            if flag == "--status-cli"
                && std::path::Path::new(cli).is_absolute()
                && std::path::Path::new(checkout).is_absolute() =>
        {
            Some((cli.into(), checkout.into()))
        }
        _ => return Err(USAGE.into()),
    };
    let doc = input(io::stdin().lock())?;
    if tool.is_some() && doc.get("status").is_some() {
        return Err(USAGE.into());
    }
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
    #[cfg(unix)]
    if let Some((cli, checkout)) = tool {
        use pm_data::goldbach_receipt::PendingObservation;
        if let Some(pending) = PendingObservation::start(&pool, key, now)
            .await
            .map_err(|_| "invalid local upload state")?
        {
            let (status, requested) =
                tokio::task::spawn_blocking(move || read_evidence(&cli, &checkout))
                    .await
                    .map_err(|_| "status check failed")?
                    .ok_or("status check failed")?;
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
            let result = pending
                .finish(
                    &pool,
                    now,
                    Observation {
                        status: &status,
                        requested: &requested,
                    },
                    apply,
                )
                .await
                .map_err(|_| "unable to reconcile upload; check evidence and database state")?;
            return report(result, apply);
        }
    }
    let result = if apply {
        reconcile(&pool, key, now, observed).await
    } else {
        preview(&pool, key, now, observed).await
    }
    .map_err(|_| "unable to reconcile upload; check evidence and database state")?;
    report(result, apply)
}

#[cfg(unix)]
fn read_evidence(cli: &std::path::Path, checkout: &std::path::Path) -> Option<(Value, Value)> {
    use std::{fs::OpenOptions, os::unix::fs::OpenOptionsExt};
    let git = checkout.join(".git");
    if !git.symlink_metadata().ok()?.is_dir() {
        return None;
    }
    let path = git.join("goldbach-lease.json");
    let marker = || -> Option<Value> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > LIMIT {
            return None;
        }
        let lease: Value = serde_json::from_slice(&bytes).ok()?;
        let requested = lease.get("requested")?.as_object()?;
        Some(
            serde_json::json!({"head":requested.get("head"),"uploaded":requested.get("uploaded"),"submission_id":requested.get("submission_id")}),
        )
    };
    let requested = marker()?;
    let site = std::env::var("GOLDBACH_SITE").ok()?;
    let status = pm_host::gateway_status::read_status_at(cli, checkout, &site).ok()?;
    if marker()? != requested {
        return None;
    }
    Some((status, requested))
}

fn report(result: Recovery, apply: bool) -> Result<(), Box<dyn Error>> {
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
