use crate::{ident, Failure, Result};
use futures_util::TryStreamExt;
use serde_json::{json, Value};
use sqlx::{
    sqlite::{SqliteConnectOptions, SqliteRow},
    Connection, PgConnection, Row, SqliteConnection, TypeInfo, ValueRef,
};
use std::{collections::BTreeMap, path::Path};

pub type Tables = BTreeMap<String, (i64, Vec<String>)>;

pub async fn open(path: &Path) -> Result<SqliteConnection> {
    if !path.is_file() {
        return Err(Failure("source file required"));
    }
    for suffix in ["-wal", "-journal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        if Path::new(&name).try_exists().unwrap_or(true) {
            return Err(Failure("use a standalone SQLite backup without sidecars"));
        }
    }
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .immutable(true)
        .pragma("trusted_schema", "OFF")
        .pragma("query_only", "ON");
    let mut src = SqliteConnection::connect_with(&opts).await?;
    let check: String = sqlx::query_scalar("PRAGMA integrity_check(1)")
        .fetch_one(&mut src)
        .await?;
    if check != "ok"
        || sqlx::query("PRAGMA foreign_key_check")
            .fetch_optional(&mut src)
            .await?
            .is_some()
    {
        return Err(Failure("SQLite integrity check failed"));
    }
    Ok(src)
}
pub async fn inspect(src: &mut SqliteConnection) -> Result<Tables> {
    let names: Vec<(String, String)> = sqlx::query_as(
        "SELECT name,type FROM pragma_table_list
        WHERE schema='main' AND name NOT GLOB 'sqlite_*' AND type<>'view'",
    )
    .fetch_all(&mut *src)
    .await?;
    let mut out = Tables::new();
    for (name, kind) in names {
        if kind != "table" {
            return Err(Failure("unsupported virtual or shadow table"));
        }
        if name == "schema_migrations" {
            continue;
        }
        let columns = sqlx::query_scalar("SELECT name FROM pragma_table_info(?) ORDER BY cid")
            .bind(&name)
            .fetch_all(&mut *src)
            .await?;
        let count = sqlx::query_scalar(&format!("SELECT count(*) FROM main.{}", ident(&name)))
            .fetch_one(&mut *src)
            .await?;
        out.insert(name, (count, columns));
    }
    Ok(out)
}
fn cell(row: &SqliteRow, index: usize, table: &str, name: &str, ty: &str) -> Result<Value> {
    let raw = row.try_get_raw(index)?;
    if raw.is_null() {
        return Ok(Value::Null);
    }
    let mut value = match raw.type_info().name() {
        "INTEGER" => row.try_get::<i64, _>(index)?.to_string(),
        "REAL" => {
            let n = row.try_get::<f64, _>(index)?;
            if !n.is_finite() {
                return Err(Failure("non-finite SQLite number"));
            }
            n.to_string()
        }
        "TEXT" => row.try_get::<String, _>(index)?,
        "BLOB" => {
            let bytes = row.try_get::<Vec<u8>, _>(index)?;
            if ty == "bytea" {
                return Ok(json!(format!("\\x{}", hex::encode(bytes))));
            }
            String::from_utf8(bytes).map_err(|_| Failure("non-UTF8 source text"))?
        }
        _ => return Err(Failure("unsupported SQLite value")),
    };
    if table == "verifier_admissions" && name == "tier" {
        value = match value.as_str() {
            "shared" => "basic".into(),
            "advanced" => "heavy".into(),
            _ => value,
        };
    }
    if ty == "bytea" {
        value = format!("\\x{}", hex::encode(value));
    }
    // Keep JSON as text until PostgreSQL casts the column. This preserves
    // JSON null and JSON strings independently of SQL NULL and ordinary text.
    Ok(Value::String(value))
}

pub async fn stage(
    src: &mut SqliteConnection,
    pg: &mut PgConnection,
    table: &str,
    temp: &str,
    cols: &[(String, String)],
    batch: usize,
) -> Result<i64> {
    let fields = cols
        .iter()
        .map(|(name, _)| ident(name))
        .collect::<Vec<_>>()
        .join(",");
    let without_rowid: i64 =
        sqlx::query_scalar("SELECT wr FROM pragma_table_list WHERE schema='main' AND name=?")
            .bind(table)
            .fetch_one(&mut *src)
            .await?;
    let order = if without_rowid == 0 {
        "rowid".to_owned()
    } else {
        let keys: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info(?) WHERE pk>0 ORDER BY pk")
                .bind(table)
                .fetch_all(&mut *src)
                .await?;
        keys.iter().map(|k| ident(k)).collect::<Vec<_>>().join(",")
    };
    let query = format!(
        "SELECT {fields} FROM main.{} ORDER BY {order}",
        ident(table)
    );
    let casts = cols
        .iter()
        .enumerate()
        .map(|(i, (_, ty))| format!("(item ->> {i})::pg_catalog.{}", ident(ty)))
        .collect::<Vec<_>>()
        .join(",");
    let insert = format!("INSERT INTO {temp} ({fields}) SELECT {casts} FROM json_array_elements($1::json) AS rows(item)");
    let mut rows = sqlx::query(&query).fetch(&mut *src);
    let mut count = 0;
    loop {
        let mut block = Vec::new();
        let mut bytes = 0;
        while block.len() < batch && bytes < 4 * 1024 * 1024 {
            let Some(row) = rows.try_next().await? else {
                break;
            };
            let mut object = Vec::with_capacity(cols.len());
            for (i, (name, ty)) in cols.iter().enumerate() {
                object.push(cell(&row, i, table, name, ty)?);
            }
            let encoded = Value::Array(object).to_string();
            bytes += encoded.len();
            block.push(encoded);
        }
        if block.is_empty() {
            break;
        }
        let data = format!("[{}]", block.join(","));
        sqlx::query(&insert).bind(data).execute(&mut *pg).await?;
        count += block.len() as i64;
    }
    Ok(count)
}
