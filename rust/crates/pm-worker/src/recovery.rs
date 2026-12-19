//! Durable write-ahead fences for personal verification completions.
use crate::{lease::State, Error};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{path::Path, sync::Mutex, time::Duration};

/// Local records contain hashes and epoch only. No credentials, proof or receipt text.
#[derive(Debug, PartialEq, Eq)]
pub struct PendingCompletion {
    pub job_hash: String,
    pub epoch: i32,
    pub report_hash: String,
}

/// One local SQLite file can be shared across processes, hosts, and workers.
/// Keep it in a persistent directory controlled by the Worker operator.
pub struct CompletionJournal {
    db: Mutex<Connection>,
}

fn hash(value: &Value) -> String {
    hex::encode(Sha256::digest(value.to_string().as_bytes()))
}
struct Key {
    scope: String,
    job: String,
    epoch: i32,
}
impl Key {
    fn new(host: &str, worker: &str, job: &str, epoch: i32) -> Self {
        Self {
            scope: scope(host, worker),
            job: hash(&json!(job)),
            epoch,
        }
    }
}
fn scope(host: &str, worker: &str) -> String {
    hash(&json!([host.strip_suffix('/').unwrap_or(host), worker]))
}

impl CompletionJournal {
    pub fn open(path: &Path) -> Result<Self, Error> {
        if !path.is_absolute() {
            return Err(Error::Journal);
        }
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| Error::Journal)?;
        db.busy_timeout(Duration::from_secs(5))
            .map_err(|_| Error::Journal)?;
        db.execute_batch(
            "PRAGMA synchronous=EXTRA;
            CREATE TABLE IF NOT EXISTS worker_completions_v1 (
                scope TEXT NOT NULL, job TEXT NOT NULL, epoch INTEGER NOT NULL CHECK(epoch>0),
                report TEXT NOT NULL, confirmed INTEGER NOT NULL CHECK(confirmed IN (0,1)),
                PRIMARY KEY(scope,job,epoch)) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS worker_pending_claims_v1 (
                scope TEXT PRIMARY KEY,
                claim_id TEXT NOT NULL CHECK(length(claim_id) > 0 AND length(claim_id) <= 128)
            ) WITHOUT ROWID;",
        )
        .map_err(|_| Error::Journal)?;
        Ok(Self { db: Mutex::new(db) })
    }
    /// Recovery diagnostics for a configured origin (including its path) and worker.
    pub(crate) fn pending(
        &self,
        host: &str,
        worker: &str,
    ) -> Result<Vec<PendingCompletion>, Error> {
        let db = self.db.lock().map_err(|_| Error::Journal)?;
        let mut stmt = db
            .prepare(
                "SELECT job,epoch,report FROM worker_completions_v1
             WHERE scope=?1 AND confirmed=0 ORDER BY job,epoch",
            )
            .map_err(|_| Error::Journal)?;
        let rows = stmt
            .query_map([scope(host, worker)], |row| {
                Ok(PendingCompletion {
                    job_hash: row.get(0)?,
                    epoch: row.get(1)?,
                    report_hash: row.get(2)?,
                })
            })
            .map_err(|_| Error::Journal)?;
        rows.collect::<rusqlite::Result<_>>()
            .map_err(|_| Error::Journal)
    }
    pub(crate) fn lookup(
        &self,
        host: &str,
        worker: &str,
        job: &str,
        epoch: i32,
    ) -> Result<Option<State>, Error> {
        let k = Key::new(host, worker, job, epoch);
        let db = self.db.lock().map_err(|_| Error::Journal)?;
        db.query_row(
            "SELECT confirmed FROM worker_completions_v1 WHERE scope=?1 AND job=?2 AND epoch=?3",
            params![k.scope, k.job, k.epoch],
            |r| r.get::<_, bool>(0),
        )
        .optional()
        .map(|found| {
            found.map(|done| {
                if done {
                    State::Confirmed
                } else {
                    State::Unconfirmed
                }
            })
        })
        .map_err(|_| Error::Journal)
    }
    pub(crate) fn reserve(
        &self,
        host: &str,
        worker: &str,
        job: &str,
        epoch: i32,
        report: &Value,
    ) -> Result<Reservation, Error> {
        let key = Key::new(host, worker, job, epoch);
        let report = hash(report);
        let db = self.db.lock().map_err(|_| Error::Journal)?;
        let n = db
            .execute(
                "INSERT INTO worker_completions_v1(scope,job,epoch,report,confirmed)
             VALUES(?1,?2,?3,?4,0) ON CONFLICT(scope,job,epoch) DO NOTHING",
                params![key.scope, key.job, key.epoch, report],
            )
            .map_err(|_| Error::Journal)?;
        if n == 1 {
            return Ok(Reservation::New(Ticket { key, report }));
        }
        let (prior, confirmed): (String, bool) = db
            .query_row(
                "SELECT report,confirmed FROM worker_completions_v1
             WHERE scope=?1 AND job=?2 AND epoch=?3",
                params![key.scope, key.job, key.epoch],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|_| Error::Journal)?;
        if prior != report {
            return Err(Error::CompletionConflict);
        }
        Ok(if confirmed {
            Reservation::Confirmed
        } else {
            Reservation::Unconfirmed
        })
    }
    pub(crate) fn confirm(&self, ticket: Ticket) -> Result<(), Error> {
        let db = self.db.lock().map_err(|_| Error::Journal)?;
        let n = db
            .execute(
                "UPDATE worker_completions_v1 SET confirmed=1
             WHERE scope=?1 AND job=?2 AND epoch=?3 AND report=?4 AND confirmed=0",
                params![
                    ticket.key.scope,
                    ticket.key.job,
                    ticket.key.epoch,
                    ticket.report
                ],
            )
            .map_err(|_| Error::Journal)?;
        if n != 1 {
            return Err(Error::Journal);
        }
        Ok(())
    }
    pub(crate) fn release(&self, ticket: Ticket) -> Result<(), Error> {
        let db = self.db.lock().map_err(|_| Error::Journal)?;
        db.execute(
            "DELETE FROM worker_completions_v1
             WHERE scope=?1 AND job=?2 AND epoch=?3 AND report=?4 AND confirmed=0",
            params![
                ticket.key.scope,
                ticket.key.job,
                ticket.key.epoch,
                ticket.report
            ],
        )
        .map_err(|_| Error::Journal)?;
        Ok(())
    }
    pub(crate) fn pending_claim(&self, host: &str, worker: &str) -> Result<Option<String>, Error> {
        let db = self.db.lock().map_err(|_| Error::Journal)?;
        db.query_row(
            "SELECT claim_id FROM worker_pending_claims_v1 WHERE scope=?1",
            params![scope(host, worker)],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| Error::Journal)
    }
    pub(crate) fn save_pending_claim(
        &self,
        host: &str,
        worker: &str,
        claim_id: &str,
    ) -> Result<(), Error> {
        let db = self.db.lock().map_err(|_| Error::Journal)?;
        db.execute(
            "INSERT INTO worker_pending_claims_v1(scope, claim_id) VALUES (?1, ?2)
             ON CONFLICT(scope) DO UPDATE SET claim_id=excluded.claim_id",
            params![scope(host, worker), claim_id],
        )
        .map_err(|_| Error::Journal)?;
        Ok(())
    }
    pub(crate) fn clear_pending_claim(&self, host: &str, worker: &str) -> Result<(), Error> {
        let db = self.db.lock().map_err(|_| Error::Journal)?;
        db.execute(
            "DELETE FROM worker_pending_claims_v1 WHERE scope=?1",
            params![scope(host, worker)],
        )
        .map_err(|_| Error::Journal)?;
        Ok(())
    }
}
pub(crate) struct Ticket {
    key: Key,
    report: String,
}
pub(crate) enum Reservation {
    New(Ticket),
    Confirmed,
    Unconfirmed,
}

#[test]
fn rejected_completion_releases_only_its_pending_epoch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.sqlite");
    let journal = CompletionJournal::open(&path).unwrap();
    let reserve = |epoch| {
        journal
            .reserve("fixture", "worker", "job", epoch, &Value::Null)
            .unwrap()
    };
    let Reservation::New(first) = reserve(1) else {
        panic!()
    };
    let Reservation::New(second) = reserve(2) else {
        panic!()
    };
    journal.confirm(first).unwrap();
    assert!(matches!(reserve(2), Reservation::Unconfirmed));
    journal.release(second).unwrap();
    drop(journal);
    let reopened = CompletionJournal::open(&path).unwrap();
    assert!(matches!(
        reopened
            .reserve("fixture", "worker", "job", 1, &Value::Null)
            .unwrap(),
        Reservation::Confirmed
    ));
    assert!(matches!(
        reopened
            .reserve("fixture", "worker", "job", 2, &Value::Null)
            .unwrap(),
        Reservation::New(_)
    ));
}
