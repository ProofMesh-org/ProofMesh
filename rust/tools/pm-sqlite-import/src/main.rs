//! Offline import from a closed SQLite snapshot into a migrated PostgreSQL schema.
mod settings;
mod source;
mod target;
use serde_json::{json, Value};
use sqlx::{Connection, PgConnection};
use std::{env, path::PathBuf, process::ExitCode};

#[derive(Debug)]
struct Failure(&'static str);
impl From<sqlx::Error> for Failure {
    fn from(err: sqlx::Error) -> Self {
        // Database messages may contain data or connection details.
        Self(
            match err.as_database_error().and_then(|e| e.code()).as_deref() {
                Some("23505") => "duplicate key",
                Some("23503") => "foreign key violation",
                Some("23502") => "required value missing",
                Some("23514") => "check constraint failed",
                Some("55P03") => "target busy",
                _ => "database or conversion error",
            },
        )
    }
}
type Result<T> = std::result::Result<T, Failure>;
fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Dry,
    Import,
    Verify,
}
struct Args {
    file: PathBuf,
    legacy: Option<PathBuf>,
    schema: Option<String>,
    mode: Mode,
    batch: usize,
}
const USAGE: &str = concat!(
    "pm-sqlite-import --sqlite SNAPSHOT [--schema NAME] [--batch-size N] ",
    "[--legacy-state-dir DIR] (--dry-run | --import | --verify-only)"
);
impl Args {
    fn parse() -> Result<Self> {
        let mut args = env::args_os().skip(1);
        let (mut file, mut schema, mut mode, mut batch) = (None, None, None, None);
        let mut legacy = None;
        while let Some(arg) = args.next() {
            let mut next = || args.next().ok_or(Failure(USAGE));
            match arg.to_str() {
                Some("--legacy-state-dir") if legacy.is_none() => {
                    legacy = Some(PathBuf::from(next()?))
                }
                Some("--sqlite") if file.is_none() => file = Some(PathBuf::from(next()?)),
                Some("--schema") if schema.is_none() => {
                    schema = Some(next()?.into_string().map_err(|_| Failure(USAGE))?)
                }
                Some("--batch-size") if batch.is_none() => {
                    batch = Some(
                        next()?
                            .to_str()
                            .and_then(|s| s.parse::<usize>().ok())
                            .filter(|n| (1..=4096).contains(n))
                            .ok_or(Failure(USAGE))?,
                    )
                }
                Some("--dry-run") if mode.is_none() => mode = Some(Mode::Dry),
                Some("--verify-only") if mode.is_none() => mode = Some(Mode::Verify),
                Some("--import") if mode.is_none() => mode = Some(Mode::Import),
                _ => return Err(Failure(USAGE)),
            }
        }
        Ok(Self {
            legacy,
            file: file.ok_or(Failure(USAGE))?,
            schema: schema.or_else(|| env::var("PROOFMESH_DB_SCHEMA").ok()),
            mode: mode.ok_or(Failure(USAGE))?,
            batch: batch.unwrap_or(500),
        })
    }
}
async fn run(args: Args) -> Result<Value> {
    let mut src = source::open(&args.file).await?;
    let tables = source::inspect(&mut src).await?;
    let settings = settings::discover(&args.file, args.legacy.as_deref())?;
    if args.mode == Mode::Dry {
        return Ok(
            json!({"mode":"dry-run","source":tables,"legacy_keys":settings.keys().collect::<Vec<_>>()}),
        );
    }
    let schema = args
        .schema
        .ok_or(Failure("explicit target schema required"))?;
    let dsn = env::var("PROOFMESH_DATABASE_URL")
        .or_else(|_| env::var("DATABASE_URL"))
        .map_err(|_| Failure("missing database URL"))?;
    pm_data::PgPoolConfig::new(&dsn)
        .with_schema(&schema)
        .validate()
        .map_err(|_| Failure("invalid target schema"))?;
    let mut pg = PgConnection::connect(&dsn).await?;
    let report = target::transfer(
        &mut src, &mut pg, &schema, tables, args.mode, args.batch, settings,
    )
    .await?;
    Ok(report)
}
#[tokio::main]
async fn main() -> ExitCode {
    if env::args_os().nth(1).is_some_and(|s| s == "--help") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    match Args::parse() {
        Err(e) => {
            eprintln!("{}", e.0);
            ExitCode::from(2)
        }
        Ok(args) => match run(args).await {
            Ok(v) => {
                println!("{v}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("import: {}", e.0);
                ExitCode::FAILURE
            }
        },
    }
}
