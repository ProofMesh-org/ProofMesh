//! One timer tick for existing Host tasks. No lease acquisition or upload API.
use crate::gateway_status::{read_catalogue, StatusError};
use async_trait::async_trait;
use pm_data::{
    goldbach_sync::{catalogue::Scan, priority::Batch, Checkpoint},
    DataError, PgPoolHandle,
};
use pm_domain::goldbach_sync::{Decision, Detail, Tier};
use pm_service::goldbach::catalogue::ReadError;
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[async_trait]
pub trait Reader: Sync {
    async fn catalogue(&self) -> Result<Value, ReadError>;
    async fn detail(&self, id: &str) -> Result<Value, ReadError>;
}

pub struct PublicReader {
    cli: PathBuf,
    client: reqwest::Client,
    endpoint: reqwest::Url,
}
impl PublicReader {
    pub fn new(cli: PathBuf, site: &str) -> Result<Self, ReadError> {
        let mut url = reqwest::Url::parse(site).map_err(|_| ReadError::InvalidPage)?;
        if !cli.is_absolute()
            || !cli.is_file()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
            || !(url.scheme() == "https"
                || (url.scheme() == "http"
                    && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))))
        {
            return Err(ReadError::InvalidPage);
        }
        url.set_path("/api/task");
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| ReadError::Unavailable)?;
        Ok(Self {
            cli,
            client,
            endpoint: url,
        })
    }
}
const MAX_RETRY_AFTER_SECS: f64 = 3600.0;

fn retry_at(raw: &str, now: f64) -> f64 {
    let raw = raw.trim();
    if let Ok(seconds) = raw.parse::<u64>() {
        return now + (seconds.max(1) as f64).min(MAX_RETRY_AFTER_SECS);
    }
    httpdate::parse_http_date(raw)
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(now + 60., |d| {
            d.as_secs_f64().clamp(now + 1., now + MAX_RETRY_AFTER_SECS)
        })
}
#[async_trait]
impl Reader for PublicReader {
    async fn catalogue(&self) -> Result<Value, ReadError> {
        let cli = self.cli.clone();
        let site = self.endpoint.origin().ascii_serialization();
        tokio::task::spawn_blocking(move || read_catalogue(&cli, &site))
            .await
            .map_err(|_| ReadError::Unavailable)?
            .map_err(|error| {
                // Keep the upstream retry window instead of flattening a 429
                // into Unavailable, so the sync loop can honor the backoff.
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|t| t.as_secs_f64())
                    .unwrap_or(0.);
                match error {
                    StatusError::RateLimited(seconds) => {
                        ReadError::RateLimited(now + seconds as f64)
                    }
                    _ => ReadError::Unavailable,
                }
            })
    }
    async fn detail(&self, id: &str) -> Result<Value, ReadError> {
        let mut url = self.endpoint.clone();
        url.query_pairs_mut().append_pair("lemma", id);
        let mut response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|_| ReadError::Unavailable)?;
        if response.status().as_u16() == 429 {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| ReadError::Unavailable)?
                .as_secs_f64();
            let raw = response
                .headers()
                .get("retry-after")
                .and_then(|h| h.to_str().ok())
                .unwrap_or("");
            return Err(ReadError::RateLimited(retry_at(raw, now)));
        }
        if !response.status().is_success() {
            return Err(ReadError::Unavailable);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| ReadError::Unavailable)? {
            if bytes.len() + chunk.len() > 1024 * 1024 {
                return Err(ReadError::Limit);
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| ReadError::InvalidPage)
    }
}

#[derive(Debug)]
pub enum Error {
    Storage(DataError),
    Read(ReadError),
}
impl From<DataError> for Error {
    fn from(e: DataError) -> Self {
        Self::Storage(e)
    }
}
impl From<ReadError> for Error {
    fn from(e: ReadError) -> Self {
        Self::Read(e)
    }
}

async fn details(
    reader: &impl Reader,
    ids: &[String],
    manifest: Option<&Value>,
) -> Result<Vec<Detail>, ReadError> {
    let mut values = Vec::new();
    let mut verdicts = std::collections::BTreeMap::new();
    if let Some(doc) = manifest {
        for gap in doc["gaps"].as_array().ok_or(ReadError::InvalidPage)? {
            verdicts.insert(
                gap["id"].as_str().ok_or(ReadError::InvalidPage)?,
                &gap["proved"],
            );
        }
    }
    for id in ids {
        if id.len() > 200 || !pm_domain::is_goldbach_gap_id(id) {
            return Err(ReadError::InvalidPage);
        }
        let raw = reader.detail(id).await?;
        if manifest.is_some() && verdicts.get(id.as_str()).copied() != Some(&raw["proved"]) {
            return Err(ReadError::Changed);
        }
        values.push(Detail::parse(id, &raw).ok_or(ReadError::InvalidPage)?);
    }
    Ok(values)
}
fn report(
    tier: Tier,
    version: i64,
    ids: &[String],
    missing: &[String],
    apply: bool,
    at: f64,
) -> Value {
    let mut report = json!({
        "tier":match tier {Tier::Full=>"full",Tier::Priority=>"priority"}, "state":if apply {"committed"}else{"preview"},
        "version":version,"checked":ids,"missing":missing,"at":at,
    });
    if apply {
        report["operation_id"] = json!(pm_data::goldbach_sync::priority::operation_id(
            tier, version
        ));
    }
    report
}
fn deferred(until: f64, apply: bool) -> Value {
    json!({"state":if apply {"deferred"}else{"would_defer"},"retry_after":until})
}
async fn full(
    pool: &PgPoolHandle,
    reader: &impl Reader,
    scan: Scan,
    now: f64,
    apply: bool,
) -> Result<Value, Error> {
    let version = scan.checkpoint().version();
    let manifest = match reader.catalogue().await {
        Err(ReadError::RateLimited(until)) if until.is_finite() && until > now => {
            if apply {
                scan.defer(pool, until).await?;
            }
            return Ok(deferred(until, apply));
        }
        other => other?,
    };
    let plan = scan.plan(pool, &manifest).await?;
    let ids: Vec<_> = plan.ids().map(str::to_owned).collect();
    let missing = plan.missing().to_vec();
    let rows = match details(reader, &ids, Some(&manifest)).await {
        Err(ReadError::RateLimited(until)) if until.is_finite() && until > now => {
            if apply {
                plan.defer(pool, until).await?;
            }
            return Ok(deferred(until, apply));
        }
        other => other?,
    };
    let version = if apply {
        plan.apply(pool, rows, now).await?.version()
    } else {
        version
    };
    Ok(report(Tier::Full, version, &ids, &missing, apply, now))
}
async fn priority(
    pool: &PgPoolHandle,
    reader: &impl Reader,
    now: f64,
    apply: bool,
    version: i64,
) -> Result<Value, Error> {
    let plan = Batch::plan(pool, now, 32).await?;
    if plan.checkpoint().version() != version {
        return Err(DataError::Conflict("sync checkpoint changed".into()).into());
    }
    let ids = plan.ids().to_vec();
    let rows = match details(reader, &ids, None).await {
        Err(ReadError::RateLimited(until)) if until.is_finite() && until > now => {
            if apply {
                plan.defer(pool, until).await?;
            }
            return Ok(deferred(until, apply));
        }
        other => other?,
    };
    let version = if apply {
        plan.apply(pool, rows, now).await?.version()
    } else {
        version
    };
    Ok(report(Tier::Priority, version, &ids, &[], apply, now))
}

/// One invocation per timer fire. A failed full read must not starve due
/// priority checks. A rate limit always stops both tiers for this source.
pub async fn tick(
    pool: &PgPoolHandle,
    reader: &impl Reader,
    now: f64,
    apply: bool,
) -> Result<Value, Error> {
    let mut tx = pool.begin_read_only().await?;
    let checkpoint = Checkpoint::load(&mut tx, pm_domain::goldbach_sync::Source::Host).await?;
    tx.commit().await.map_err(DataError::from)?;
    let version = checkpoint.version();
    let p = checkpoint.progress();
    match p.due(now, 300., 15.) {
        Decision::Idle => Ok(json!({"state":"idle","version":version})),
        Decision::Deferred(until) => {
            Ok(json!({"state":"deferred","retry_after":until,"version":version}))
        }
        Decision::Run(Tier::Priority) => priority(pool, reader, now, apply, version).await,
        Decision::Run(Tier::Full) => {
            let scan = Scan::start(pool, now).await?;
            if scan.checkpoint().version() != version {
                return Err(DataError::Conflict("sync checkpoint changed".into()).into());
            }
            match full(pool, reader, scan, now, apply).await {
                Err(Error::Read(ReadError::Unavailable))
                    if now - p.last_priority_sync_at >= 15. =>
                {
                    let mut result = priority(pool, reader, now, apply, version).await?;
                    result["full_read_failed"] = json!(true);
                    Ok(result)
                }
                other => other,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retry_after_seconds_dates_and_fallback() {
        assert_eq!(retry_at("120", 10.), 130.);
        assert_eq!(retry_at("Thu, 01 Jan 1970 00:01:30 GMT", 10.), 90.);
        assert_eq!(retry_at("bad", 10.), 70.);
        assert_eq!(retry_at("0", 10.), 11.);
        assert_eq!(retry_at("9999999999", 10.), 10. + MAX_RETRY_AFTER_SECS);
        assert_eq!(
            retry_at("Thu, 01 Jan 2099 00:00:00 GMT", 10.),
            10. + MAX_RETRY_AFTER_SECS
        );
    }
    #[test]
    fn restrict_public_reader_origin() {
        let cli = std::env::current_exe().unwrap();
        for bad in [
            "http://example.invalid",
            "https://user@example.invalid",
            "https://example.invalid/private",
            "https://example.invalid?token=x",
            "https://example.invalid/#x",
        ] {
            assert!(PublicReader::new(cli.clone(), bad).is_err());
        }
    }
}
