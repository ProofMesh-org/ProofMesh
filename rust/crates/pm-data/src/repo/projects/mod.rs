//! Project-scoped storage. Each operation holds one connection through commit.
//! The member list is fixed at project creation. Only the owner can replace
//! bindings. Project membership never follows a bench into a different project.
mod catalog;
mod delivery;
mod dispatch_guard;
mod knowledge;
mod list;
mod runner;
mod settlement;
mod transaction;
mod work;

pub use runner::ProjectRunnerPreflight;
use transaction::execute;

use super::{cluster, PgRepositories};
use crate::DataError;
use async_trait::async_trait;
use pm_domain::{
    projects::{ProjectAction, ProjectPage},
    DomainError,
};
use serde_json::Value;
use sqlx::PgConnection;
use std::time::Duration;

#[async_trait]
pub trait ProjectRepository: Send + Sync {
    async fn list_projects(
        &self,
        actor: Option<&str>,
        page: &ProjectPage,
    ) -> Result<Value, DomainError>;

    async fn project_action(
        &self,
        project: &str,
        actor: Option<&str>,
        action: &ProjectAction,
        lease_ttl: Duration,
        guard_ttl: Option<Duration>,
    ) -> Result<Value, DomainError>;
}

struct Failure(DomainError);
type DbResult<T> = Result<T, Failure>;

fn missing() -> Failure {
    Failure(DomainError::NotFound("project_resource_not_found".into()))
}
fn conflict(code: &str) -> Failure {
    Failure(DomainError::Conflict(code.into()))
}
fn forbidden(code: &str) -> Failure {
    Failure(DomainError::Forbidden(code.into()))
}

impl From<DataError> for Failure {
    fn from(error: DataError) -> Self {
        match error {
            DataError::Unavailable(_) | DataError::PoolTimeout(_) => Self(
                DomainError::ServiceUnavailable("project_store_unavailable".into()),
            ),
            _ => Self(DomainError::Internal("internal_error".into())),
        }
    }
}

impl From<sqlx::Error> for Failure {
    fn from(error: sqlx::Error) -> Self {
        if matches!(error, sqlx::Error::RowNotFound) {
            return missing();
        }
        if let Some(db) = error.as_database_error() {
            if db.code().as_deref() == Some("55000") && db.message() == "dispatch_guard_active" {
                return conflict("dispatch_guard_active");
            }
            if db.code().as_deref() == Some("P0001") && db.message().contains("reversal") {
                return conflict("invalid_settlement_reversal");
            }
            match db.code().as_deref() {
                Some("23505" | "40001" | "40P01") => return conflict("concurrent_change"),
                Some("22P02" | "22P05" | "22003") => {
                    return Self(DomainError::BadRequest("invalid_project_json".into()))
                }
                _ => {}
            }
        }
        // Do not send database text, which may contain submitted content,
        // to the shared checkpoint log or the HTTP response.
        let code = error.as_database_error().and_then(|e| e.code());
        tracing::error!(?code, "project storage failure");
        if crate::error::is_unavailable_sqlstate(code.as_deref())
            || matches!(
                error,
                sqlx::Error::PoolClosed
                    | sqlx::Error::PoolTimedOut
                    | sqlx::Error::Io(_)
                    | sqlx::Error::Tls(_)
            )
        {
            Self(DomainError::ServiceUnavailable(
                "project_store_unavailable".into(),
            ))
        } else {
            Self(DomainError::Internal("internal_error".into()))
        }
    }
}

#[async_trait]
impl ProjectRepository for PgRepositories {
    async fn list_projects(
        &self,
        actor: Option<&str>,
        page: &ProjectPage,
    ) -> Result<Value, DomainError> {
        list::projects(self, actor, page).await.map_err(|e| e.0)
    }

    async fn project_action(
        &self,
        project: &str,
        actor: Option<&str>,
        action: &ProjectAction,
        lease_ttl: Duration,
        guard_ttl: Option<Duration>,
    ) -> Result<Value, DomainError> {
        execute(self, project, actor, action, lease_ttl, guard_ttl)
            .await
            .map_err(|e| e.0)
    }
}

async fn check_maintenance(db: &mut PgConnection) -> DbResult<()> {
    if cluster::maintenance(db).await?.enabled {
        return Err(Failure(DomainError::ServiceUnavailable(
            "host_maintenance".into(),
        )));
    }
    Ok(())
}

// All mutations append their timeline entry in the same transaction.
async fn event(
    db: &mut PgConnection,
    p: &str,
    w: &str,
    actor: &str,
    kind: &str,
    delivery: Option<&str>,
) -> DbResult<()> {
    sqlx::query(
        "INSERT INTO pm_work_events
        (project_id,work_id,actor_id,event_kind,work_version,lease_epoch,delivery_id)
        SELECT project_id,work_id,$3,$4,version,lease_epoch,$5 FROM pm_work_items
        WHERE project_id=$1 AND work_id=$2",
    )
    .bind(p)
    .bind(w)
    .bind(actor)
    .bind(kind)
    .bind(delivery)
    .execute(db)
    .await?;
    Ok(())
}
