//! Stage in private temporary relations before taking the target write locks.
use crate::{
    ident,
    source::{self, Tables},
    Failure, Mode, Result,
};
use futures_util::TryStreamExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection, SqliteConnection};
use std::collections::{BTreeMap, BTreeSet};

type Catalog = BTreeMap<String, Vec<(String, String, bool)>>;
struct Plan {
    temp: String,
    fields: String,
}

async fn catalog(pg: &mut PgConnection, schema: &str) -> Result<Catalog> {
    let mut catalog = Catalog::new();
    let rows: Vec<(String, String, String, bool)> = sqlx::query_as(
        "SELECT c.relname,a.attname,t.typname,a.attnotnull AND NOT a.atthasdef AND a.attidentity=''
        FROM pg_class c JOIN pg_attribute a ON a.attrelid=c.oid JOIN pg_type t ON t.oid=a.atttypid
        JOIN pg_namespace n ON n.oid=c.relnamespace
        WHERE n.nspname=$1 AND c.relkind='r' AND a.attnum>0 AND NOT a.attisdropped
        ORDER BY c.relname,a.attnum",
    )
    .bind(schema)
    .fetch_all(pg)
    .await?;
    for (table, name, ty, required) in rows {
        catalog.entry(table).or_default().push((name, ty, required));
    }
    if catalog.remove("schema_migrations").is_none()
        || !catalog.contains_key("verifier_worker_owners")
    {
        return Err(Failure("prepare schema using pm-host --migrate"));
    }
    Ok(catalog)
}
async fn history(pg: &mut PgConnection, schema: &str) -> Result<()> {
    let bundle = pm_data::load_schema_bundle().map_err(|_| Failure("invalid embedded bundle"))?;
    let actual: Vec<(i32, String, String)> = sqlx::query_as(&format!(
        "SELECT version,name,checksum FROM {}.schema_migrations ORDER BY version",
        ident(schema)
    ))
    .fetch_all(pg)
    .await?;
    let base = bundle.baseline;
    let mut expected = vec![(base.version, base.name, base.checksum)];
    expected.extend(
        bundle
            .migrations
            .into_iter()
            .map(|m| (m.version, m.name, m.checksum)),
    );
    if actual != expected {
        return Err(Failure("migration history mismatch"));
    }
    Ok(())
}
async fn require_empty(pg: &mut PgConnection, schema: &str, cat: &Catalog) -> Result<()> {
    for t in cat.keys() {
        let check = format!("SELECT EXISTS(SELECT FROM {}.{})", ident(schema), ident(t));
        if sqlx::query_scalar::<_, bool>(&check)
            .fetch_one(&mut *pg)
            .await?
        {
            return Err(Failure("non-empty target; use --verify-only"));
        }
    }
    Ok(())
}
async fn prepare(
    src: &mut SqliteConnection,
    pg: &mut PgConnection,
    schema: &str,
    mut tables: Tables,
    cat: &Catalog,
    batch: usize,
) -> Result<BTreeMap<String, Plan>> {
    let mut plans = BTreeMap::new();
    const OWNERS: &str = "verifier_worker_owners";
    if tables.contains_key("verifier_workers") {
        tables.entry(OWNERS.into()).or_default();
    }
    for (index, (table, (count, names))) in tables.into_iter().enumerate() {
        if count == 0 && table != OWNERS {
            continue;
        }
        let spec = cat.get(&table).ok_or(Failure("unmapped source table"))?;
        if names.iter().any(|name| {
            !spec.iter().any(|(col, _, _)| col == name)
                && !(table == "verifier_admissions" && name == "image")
        }) {
            return Err(Failure("unmapped source column"));
        }
        let mut cols = Vec::new();
        for (name, ty, required) in spec {
            if names.contains(name) {
                cols.push((name.clone(), ty.clone()));
            } else if *required && count > 0 {
                return Err(Failure("missing required column"));
            }
        }
        let fields = if table == OWNERS {
            "worker_id,member_id,first_seen_at".to_string()
        } else {
            cols.iter()
                .map(|(n, _)| ident(n))
                .collect::<Vec<_>>()
                .join(",")
        };
        if fields.is_empty() {
            return Err(Failure("no shared columns"));
        }
        let temp = format!("pg_temp.pm_import_{index}");
        let target = format!("{}.{}", ident(schema), ident(&table));
        sqlx::query(&format!(
            "CREATE TEMP TABLE {temp} AS SELECT {fields} FROM {target} WITH NO DATA"
        ))
        .execute(&mut *pg)
        .await?;
        sqlx::query(&format!(
            "ALTER TABLE {temp} ADD COLUMN __pm_order BIGSERIAL"
        ))
        .execute(&mut *pg)
        .await?;
        if count > 0 && source::stage(src, pg, &table, &temp, &cols, batch).await? != count {
            return Err(Failure("staging count mismatch"));
        }
        plans.insert(table, Plan { temp, fields });
    }
    if let Some(workers) = plans.get("verifier_workers") {
        let owners = &plans[OWNERS].temp;
        let member = if workers.fields.split(',').any(|c| c == "\"member_id\"") {
            "w.member_id"
        } else {
            "NULL"
        };
        sqlx::query(&format!(
            "INSERT INTO {owners}(worker_id,member_id)
            SELECT w.worker_id,{member} FROM {} w
            WHERE NOT EXISTS(SELECT FROM {owners} o WHERE o.worker_id=w.worker_id)",
            workers.temp
        ))
        .execute(&mut *pg)
        .await?;
    }
    Ok(plans)
}
/// Match the historical importer's smallest-ready-row order for generated
/// node sequence values. Keep cycles in source order after acyclic rows.
fn parent_first(rows: Vec<(i64, String, Option<String>)>) -> Vec<i64> {
    let by_id: BTreeMap<_, _> = rows.iter().map(|(key, id, _)| (id, *key)).collect();
    let mut remaining = BTreeSet::new();
    let mut ready = BTreeSet::new();
    let mut children: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for (key, _, parent) in &rows {
        remaining.insert(*key);
        if let Some(parent) = parent
            .as_ref()
            .and_then(|p| by_id.get(p))
            .filter(|p| *p != key)
        {
            children.entry(*parent).or_default().push(*key);
        } else {
            ready.insert(*key);
        }
    }
    let mut ordered = Vec::with_capacity(rows.len());
    while let Some(key) = ready.pop_first() {
        ordered.push(key);
        remaining.remove(&key);
        if let Some(next) = children.remove(&key) {
            ready.extend(next);
        }
    }
    ordered.extend(remaining);
    ordered
}

async fn copy(pg: &mut PgConnection, schema: &str, plans: &BTreeMap<String, Plan>) -> Result<()> {
    let edges: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.relname,p.relname FROM pg_constraint f
        JOIN pg_class c ON c.oid=f.conrelid
        JOIN pg_class p ON p.oid=f.confrelid
        JOIN pg_namespace n ON n.oid=c.relnamespace
        WHERE n.nspname=$1 AND f.contype='f' AND f.conrelid<>f.confrelid AND NOT f.condeferrable",
    )
    .bind(schema)
    .fetch_all(&mut *pg)
    .await?;
    let mut pending: BTreeSet<_> = plans.keys().cloned().collect();
    sqlx::query("SET CONSTRAINTS ALL DEFERRED")
        .execute(&mut *pg)
        .await?;
    while !pending.is_empty() {
        let table = pending
            .iter()
            .find(|name| {
                !edges
                    .iter()
                    .any(|(child, parent)| child == *name && pending.contains(parent))
            })
            .cloned()
            .ok_or(Failure("cyclic foreign keys"))?;
        let Plan { temp, fields } = &plans[&table];
        // One statement keeps self-references valid even for nullable cycles.
        let insert = format!(
            "INSERT INTO {}.{} ({fields}) SELECT {fields} FROM {temp}",
            ident(schema),
            ident(&table)
        );
        let has = |name: &str| fields.split(',').any(|col| col == ident(name));
        if table == "nodes" && has("parent_node_id") && !has("seq") {
            let rows = sqlx::query_as(&format!(
                "SELECT __pm_order,node_id,parent_node_id FROM {temp}"
            ))
            .fetch_all(&mut *pg)
            .await?;
            let sql = format!(
                "{insert} JOIN unnest($1::bigint[]) WITH ORDINALITY
                AS ranks(__pm_order,position) USING(__pm_order) ORDER BY ranks.position"
            );
            sqlx::query(&sql)
                .bind(parent_first(rows))
                .execute(&mut *pg)
                .await?;
        } else {
            sqlx::query(&format!("{insert} ORDER BY __pm_order"))
                .execute(&mut *pg)
                .await?;
        }
        pending.remove(&table);
    }
    sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *pg)
        .await?;
    Ok(())
}
async fn digest(pg: &mut PgConnection, from: &str, fields: &str) -> Result<(u64, String)> {
    let sql = format!(
        "SELECT sha256(convert_to(row_to_json(r)::text,'UTF8')) AS h
        FROM (SELECT {fields} FROM {from}) r ORDER BY h"
    );
    let mut stream = sqlx::query_scalar::<_, Vec<u8>>(&sql).fetch(pg);
    let mut hash = Sha256::new();
    let mut n = 0;
    while let Some(row) = stream.try_next().await? {
        hash.update(row);
        n += 1;
    }
    Ok((n, hex::encode(hash.finalize())))
}

async fn sequences(pg: &mut PgConnection, schema: &str) -> Result<Vec<(String, String, String)>> {
    Ok(sqlx::query_as(
        "SELECT t.relname,a.attname,s.relname FROM pg_depend d
        JOIN pg_class t ON t.oid=d.refobjid
        JOIN pg_class s ON s.oid=d.objid AND s.relkind='S'
        JOIN pg_namespace n ON n.oid=t.relnamespace AND n.oid=s.relnamespace
        JOIN pg_attribute a ON a.attrelid=t.oid AND a.attnum=d.refobjsubid
        WHERE d.classid='pg_class'::regclass AND d.refclassid='pg_class'::regclass
        AND n.nspname=$1 AND d.deptype IN ('a','i') ORDER BY s.relname",
    )
    .bind(schema)
    .fetch_all(pg)
    .await?)
}
async fn pause(
    pg: &mut PgConnection,
    schema: &str,
    plans: &BTreeMap<String, Plan>,
) -> Result<Vec<String>> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT c.relname,t.tgname,t.tgenabled::text FROM pg_trigger t
        JOIN pg_class c ON c.oid=t.tgrelid JOIN pg_namespace n ON n.oid=c.relnamespace
        WHERE n.nspname=$1 AND NOT t.tgisinternal AND t.tgenabled<>'D' ORDER BY 1,2",
    )
    .bind(schema)
    .fetch_all(&mut *pg)
    .await?;
    let mut restore = Vec::new();
    for (table, name, mode) in rows {
        if !plans.contains_key(&table) {
            continue;
        }
        let table = format!("{}.{}", ident(schema), ident(&table));
        let name = ident(&name);
        let mode = match mode.as_str() {
            "R" => "ENABLE REPLICA",
            "A" => "ENABLE ALWAYS",
            "O" => "ENABLE",
            _ => return Err(Failure("unsupported trigger mode")),
        };
        sqlx::query(&format!("ALTER TABLE {table} DISABLE TRIGGER {name}"))
            .execute(&mut *pg)
            .await?;
        restore.push(format!("ALTER TABLE {table} {mode} TRIGGER {name}"));
    }
    Ok(restore)
}
pub async fn transfer(
    src: &mut SqliteConnection,
    pg: &mut PgConnection,
    schema: &str,
    tables: Tables,
    mode: Mode,
    batch: usize,
    settings: crate::settings::Settings,
) -> Result<Value> {
    sqlx::query("SET search_path TO pg_catalog, pg_temp")
        .execute(&mut *pg)
        .await?;
    sqlx::query("SET lock_timeout TO '10s'")
        .execute(&mut *pg)
        .await?;
    let cat = catalog(pg, schema).await?;
    history(pg, schema).await?;
    let write = mode == Mode::Import;
    if write {
        require_empty(pg, schema, &cat).await?;
    }
    let mut plans = prepare(src, pg, schema, tables, &cat, batch).await?;
    if !settings.is_empty() {
        if !plans.contains_key("runtime_settings") {
            sqlx::query("CREATE TEMP TABLE pm_legacy_settings(name text,value text,version bigint,__pm_order bigserial)").execute(&mut *pg).await?;
            plans.insert(
                "runtime_settings".into(),
                Plan {
                    temp: "pg_temp.pm_legacy_settings".into(),
                    fields: "name,value,version".into(),
                },
            );
        }
        let temp = &plans["runtime_settings"].temp;
        for (name, value) in settings {
            let sql = format!(
                "INSERT INTO {temp}(name,value,version) SELECT $1,$2,1
                WHERE NOT EXISTS(SELECT FROM {temp} WHERE name=$1)"
            );
            sqlx::query(&sql)
                .bind(name)
                .bind(value)
                .execute(&mut *pg)
                .await?;
        }
    }
    let mut tx = pg.begin().await?;
    let target = |name: &str| format!("{}.{}", ident(schema), ident(name));
    if write {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(schema)
            .execute(&mut *tx)
            .await?;
        let list = cat
            .keys()
            .map(|name| target(name))
            .collect::<Vec<_>>()
            .join(",");
        sqlx::query(&format!("LOCK TABLE {list} IN SHARE ROW EXCLUSIVE MODE"))
            .execute(&mut *tx)
            .await?;
        require_empty(&mut tx, schema, &cat).await?;
    } else {
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
    }
    history(&mut tx, schema).await?;
    if catalog(&mut tx, schema).await? != cat {
        return Err(Failure("target schema changed"));
    }
    let seqs = sequences(&mut tx, schema).await?;
    if write {
        let restore = pause(&mut tx, schema, &plans).await?;
        // RESTART is transactional. Establish a new sequence state before any
        // implicit nextval(), so a failed import restores the pre-import state.
        for (_, _, seq) in &seqs {
            sqlx::query(&format!("ALTER SEQUENCE {} RESTART WITH 1", target(seq)))
                .execute(&mut *tx)
                .await?;
        }
        copy(&mut tx, schema, &plans).await?;
        for ddl in restore {
            sqlx::query(&ddl).execute(&mut *tx).await?;
        }
    }
    let mut report =
        json!({"mode":if write{"import"}else{"verify-only"},"tables":{},"sequences":{}});
    for table in cat.keys() {
        let Some(plan) = plans.get(table) else {
            if sqlx::query_scalar::<_, bool>(&format!(
                "SELECT EXISTS(SELECT FROM {})",
                target(table)
            ))
            .fetch_one(&mut *tx)
            .await?
            {
                return Err(Failure("unexpected target rows"));
            }
            continue;
        };
        let expected = digest(&mut tx, &plan.temp, &plan.fields).await?;
        let actual = digest(&mut tx, &target(table), &plan.fields).await?;
        if expected != actual {
            return Err(Failure("table verification failed"));
        }
        report["tables"][table] = json!({"rows":actual.0,"sha256":actual.1});
    }
    for (table, col, seq) in seqs {
        let seq = target(&seq);
        let max: Option<i64> = sqlx::query_scalar(&format!(
            "SELECT max({})::bigint FROM {}",
            ident(&col),
            target(&table)
        ))
        .fetch_one(&mut *tx)
        .await?;
        let next = max
            .unwrap_or_default()
            .max(0)
            .checked_add(1)
            .ok_or(Failure("sequence overflow"))?;
        if write {
            sqlx::query(&format!("ALTER SEQUENCE {seq} RESTART WITH {next}"))
                .execute(&mut *tx)
                .await?;
        }
        let actual: i64 = sqlx::query_scalar(&format!(
            "SELECT last_value::bigint+is_called::int FROM {seq}"
        ))
        .fetch_one(&mut *tx)
        .await?;
        if actual != next {
            return Err(Failure("sequence mismatch"));
        }
        report["sequences"][format!("{table}.{col}")] = json!(next);
    }
    tx.commit().await?;
    Ok(report)
}
