//! Build worker.pyz, its SHA-256 sidecar, and its schema-1 launch manifest.
//!
//! Run from the Engine root (or pass `--root`). ZIP_STORED uses the workspace's
//! existing ZIP writer without a compressor or external Python executable.
//! Hashes and sizes in the descriptor describe this build's actual archive.
//! The Engine deployment script and compatibility matrix verify its accompanying
//! SHA; the image runs it with `python3 -I`. The Client Worker installer checks
//! the declared size and hash; these consumers do not pin a compression method.
//! A Client switching from a deflated artifact will detect the new SHA as an update.
#[path = "build_worker/imports.rs"]
mod imports;
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    error::Error,
    fs,
    io::{Cursor, Write},
    path::{Path, PathBuf},
    process::Command,
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const USAGE: &str = "build-worker [--root REPO] [--out DIR] [--worker-version VERSION] [--runtime-json FILE] [--argv-json FILE]";
const FORBIDDEN: &[&str] = &[
    "db",
    "service",
    "server",
    "rpc",
    "verifier_pool",
    "queue_backend",
    "submissions",
    "exploration",
    "merger",
    "certificates",
    "client_setup",
    "clients",
    "provider",
    "agent_config",
    "agent_discovery",
    "dashboard",
];
const LAUNCHER: &[u8] = b"from proofmesh.worker import main\nraise SystemExit(main())\n";

struct Args {
    root: PathBuf,
    out: Option<PathBuf>,
    version: Option<String>,
    runtime: Option<PathBuf>,
    argv: Option<PathBuf>,
}
fn args(mut it: impl Iterator<Item = String>) -> Result<Option<Args>> {
    let mut opts = Args {
        root: env::current_dir()?,
        out: None,
        version: None,
        runtime: None,
        argv: None,
    };
    while let Some(flag) = it.next() {
        if matches!(flag.as_str(), "--help" | "-h") {
            return Ok(None);
        }
        let (key, inline) = flag
            .split_once('=')
            .map_or((flag.as_str(), None), |(k, v)| (k, Some(v.to_owned())));
        let value = inline
            .or_else(|| it.next().filter(|v| !v.starts_with("--")))
            .ok_or(USAGE)?;
        match key {
            "--root" => opts.root = value.into(),
            "--out" => opts.out = Some(value.into()),
            "--worker-version" => opts.version = Some(value),
            "--runtime-json" => opts.runtime = Some(value.into()),
            "--argv-json" => opts.argv = Some(value.into()),
            _ => return Err(USAGE.into()),
        }
    }
    Ok(Some(opts))
}

fn modules(package: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut members = BTreeMap::new();
    let mut pending = vec!["__init__".to_owned(), "worker".to_owned()];
    let mut external = BTreeSet::new();
    while let Some(name) = pending.pop() {
        if members.contains_key(&name) {
            continue;
        }
        if FORBIDDEN.contains(&name.as_str()) {
            return Err(format!("Worker closure includes Host-only modules: {name}").into());
        }
        let path = package.join(format!("{name}.py"));
        let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let source = std::str::from_utf8(&bytes)?.replace("\r\n", "\n");
        let parsed = imports::scan(&source).map_err(|e| format!("{name}: {e}"))?;
        external.extend(
            parsed
                .external
                .into_iter()
                .filter(|root| !imports::is_stdlib(root)),
        );
        for dep in parsed.local {
            if FORBIDDEN.contains(&dep.as_str()) {
                return Err(format!("Worker closure includes Host-only modules: {dep}").into());
            }
            if package.join(format!("{dep}.py")).is_file() {
                pending.push(dep);
            }
        }
        members.insert(name, bytes);
    }
    if !external.is_empty() {
        return Err(format!(
            "Worker closure imports non-stdlib packages: {}",
            external.into_iter().collect::<Vec<_>>().join(", ")
        )
        .into());
    }
    Ok(members)
}

fn capture<'a>(source: &'a str, pattern: &str, default: &'a str) -> &'a str {
    Regex::new(pattern)
        .unwrap()
        .captures(source)
        .and_then(|c| c.get(1))
        .map_or(default, |s| s.as_str())
}

fn py_string(value: &str) -> String {
    // Match json.dumps(..., ensure_ascii=True) in the generated Python module.
    let json = serde_json::to_string(value).unwrap();
    let mut out = String::new();
    for ch in json.chars() {
        if ch.is_ascii() && ch != '\u{7f}' {
            out.push(ch);
        } else {
            for unit in ch.encode_utf16(&mut [0; 2]) {
                use std::fmt::Write;
                write!(out, "\\u{unit:04x}").unwrap();
            }
        }
    }
    out
}

fn archive(members: &BTreeMap<String, Vec<u8>>) -> Result<Vec<u8>> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .last_modified_time(zip::DateTime::default())
        .unix_permissions(0o644);
    zip.start_file("__main__.py", opts)?;
    zip.write_all(LAUNCHER)?;
    for (name, content) in members {
        zip.start_file(format!("proofmesh/{name}.py"), opts)?;
        zip.write_all(content)?;
    }
    Ok(zip.finish()?.into_inner())
}

fn json_file(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(
        &fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?,
    )?)
}
fn launch_argv(runtime: &Value, override_path: Option<&Path>) -> Result<Vec<String>> {
    if let Some(path) = override_path {
        let values: Vec<String> = serde_json::from_value(json_file(path)?)
            .map_err(|_| "--argv-json must be a non-empty JSON array of strings")?;
        if values.is_empty() {
            return Err("--argv-json must be a non-empty JSON array of strings".into());
        }
        return Ok(values);
    }
    let mut argv: Vec<String> = [
        "{python}",
        "-I",
        "{artifact}",
        "--url",
        "{host}",
        "--token-file",
        "{token_file}",
    ]
    .map(String::from)
    .to_vec();
    if runtime["backend"] == "mock" {
        argv.push("--dev-mock".into());
    }
    if !runtime["tier"].is_null() {
        let tier = runtime["tier"]
            .as_str()
            .filter(|s| matches!(*s, "basic" | "heavy"))
            .ok_or("runtime tier must be basic or heavy")?;
        argv.extend(["--tier".into(), tier.into()]);
    }
    Ok(argv)
}

fn publish(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let mut staged = tempfile::NamedTempFile::new_in(dir)?;
    staged.write_all(bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
    }
    staged.persist(dir.join(name))?;
    Ok(())
}

fn build(opts: Args) -> Result<()> {
    let package = opts.root.join("proofmesh");
    let mut members = modules(&package)?;
    let raw = fs::read_to_string(package.join("worker_version.py"))?;
    let version = opts
        .version
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| capture(&raw, r#"WORKER_VERSION\s*=\s*"([^"]+)""#, "0.0.0").into());
    let protocol: u64 = capture(&raw, r"WORKER_PROTOCOL\s*=\s*([0-9]+)", "1").parse()?;
    let engine_version = capture(
        std::str::from_utf8(&members["__init__"])?,
        r#"__version__\s*=\s*"([^"]+)""#,
        "unknown",
    )
    .to_owned();
    if let Some(entry) = members.get_mut("worker_version") {
        *entry=format!("\"\"\"Worker build identity.\"\"\"\n\nWORKER_VERSION = {}\nWORKER_PROTOCOL = {protocol}\n",py_string(&version)).into_bytes();
    }
    let runtime = opts
        .runtime
        .as_deref()
        .map(json_file)
        .transpose()?
        .unwrap_or(Value::Null);
    let argv = launch_argv(&runtime, opts.argv.as_deref())?;
    let bytes = archive(&members)?;
    let digest = hex::encode(Sha256::digest(&bytes));
    let commit = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&opts.root)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|| "unknown".into());
    let mut manifest = json!({
        "schema":1,"worker_version":version,"engine_version":engine_version,"engine_commit":commit,
        "protocol":{"min":protocol,"max":protocol},"artifact":"worker.pyz","argv":argv,
        "files":{"worker.pyz":{"sha256":digest,"size":bytes.len()}},"modules":members.keys().collect::<Vec<_>>()
    });
    if !runtime.is_null() {
        manifest["runtime"] = runtime;
    }
    let rendered = format!("{}\n", serde_json::to_string_pretty(&manifest)?);
    let out = opts.out.unwrap_or_else(|| opts.root.join("dist/worker"));
    fs::create_dir_all(&out)?;
    publish(&out, "worker.pyz", &bytes)?;
    publish(&out, "worker.pyz.sha256", format!("{digest}\n").as_bytes())?;
    publish(&out, "worker-bundle.json", rendered.as_bytes())?;
    print!("{rendered}");
    Ok(())
}
pub fn run_with(it: impl Iterator<Item = String>) -> std::process::ExitCode {
    use std::process::ExitCode;
    match args(it).and_then(|opts| match opts {
        Some(opts) => build(opts),
        None => {
            println!("{USAGE}");
            Ok(())
        }
    }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("build-worker: {e}");
            ExitCode::from(2)
        }
    }
}
