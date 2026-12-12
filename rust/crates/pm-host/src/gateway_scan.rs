//! Read a bounded set of desks before resolving any gateway candidates.
use async_trait::async_trait;
use pm_data::{
    goldbach_sync::catalogue_cache::{Plan, Snapshot},
    DataError, PgPoolHandle, PgRepositories, PlannerWriteRepository,
};
use pm_domain::{gateway_catalogue::DeskSnapshot, DomainError};
use pm_service::goldbach::catalogue::{active_tasks, ReadError};
use serde_json::Value;
use std::collections::BTreeSet;

/// The registry must correspond to the manifest revision. A rate limit carries
/// an absolute retry deadline. Fetches never hold a database transaction.
#[async_trait]
pub trait DeskReader {
    async fn publication(&self, problem: &str) -> Result<(Value, Value), ReadError>;
    async fn page(&self, problem: &str, offset: usize, limit: usize) -> Result<Value, ReadError>;
}

#[derive(Debug)]
pub enum ScanError {
    Read(ReadError),
    Storage(DataError),
    Catalogue(DomainError),
}

struct Listing {
    manifest: Value,
    registry: Value,
    rows: Vec<Value>,
}

async fn read(
    reader: &(impl DeskReader + Sync),
    problems: &[&str],
    mut remaining: usize,
) -> Result<Vec<Listing>, ReadError> {
    let mut listings = Vec::new();
    for &problem in problems {
        let (manifest, registry) = reader.publication(problem).await?;
        let rows = active_tasks(
            |offset, limit| reader.page(problem, offset, limit),
            remaining,
        )
        .await?;
        remaining -= rows.len();
        listings.push(Listing {
            manifest,
            registry,
            rows: rows.into_values().collect(),
        });
    }
    Ok(listings)
}

/// Pin cache and cursor before any upstream access. Only a rate limit writes
/// here. A successful read returns a plan that still requires reconciliation
/// of every ID before its checkpoint and cache can be committed together.
pub async fn prepare<'a>(
    pool: &'a PgPoolHandle,
    reader: &(impl DeskReader + Sync),
    problems: &[&str],
    max_active: usize,
    at: f64,
) -> Result<Plan<'a>, ScanError> {
    let mut unique = BTreeSet::new();
    if problems.is_empty()
        || problems.iter().any(|&p| {
            p.is_empty()
                || !p
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
                || !unique.insert(p)
        })
    {
        return Err(ScanError::Read(ReadError::InvalidPage));
    }
    let snapshot = Snapshot::load(pool, at).await.map_err(ScanError::Storage)?;
    let listings = match read(reader, problems, max_active).await {
        Ok(rows) => rows,
        Err(ReadError::RateLimited(until)) if until.is_finite() && until > at => {
            snapshot.defer(until).await.map_err(ScanError::Storage)?;
            return Err(ScanError::Read(ReadError::RateLimited(until)));
        }
        Err(ReadError::RateLimited(_)) => return Err(ScanError::Read(ReadError::InvalidPage)),
        Err(e) => return Err(ScanError::Read(e)),
    };
    let desks: Vec<_> = problems
        .iter()
        .zip(&listings)
        .map(|(problem, listing)| DeskSnapshot {
            problem,
            manifest: &listing.manifest,
            registry: &listing.registry,
            active: &listing.rows,
            available: Some(listing.rows.len()),
        })
        .collect();
    let current = PgRepositories::new(pool.clone())
        .goldbach_catalogue()
        .await
        .map_err(ScanError::Catalogue)?;
    snapshot.plan(&desks, &current).map_err(ScanError::Storage)
}
