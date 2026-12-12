//! Deterministic image hand-off files for Worker packaging and Host admission.
use regex_automata::meta::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, env, fs, path::Path, process::ExitCode};

const USAGE: &str = "image-manifest --out-dir DIR --lean-toolchain TOOLCHAIN --lake-manifest-sha256 HEX --project-revision COMMIT --l1 IMAGE@sha256:HEX --probe NAME=IMPORT[,IMPORT] [--baseline-kind project|goldbach] [--runtime-tier basic|heavy] [--session-seconds N] [--dockerfile-sha256 HEX] [--l2 IMAGE] [--modules IMAGE] [--digest ARCH=HEX]";

fn matches(text: &str, pattern: &str) -> bool {
    Regex::new(&format!(r"\A(?:{pattern})\z"))
        .expect("static pattern")
        .is_match(text)
}

fn build(args: Vec<String>) -> Result<(String, Value, Value, Value, String), String> {
    let mut fields = BTreeMap::new();
    let mut probes = BTreeMap::new();
    let mut digests = BTreeMap::new();
    let mut iter = args.iter().map(String::as_str);
    while let Some(arg) = iter.next() {
        let (name, value) = match arg.split_once('=') {
            Some(pair) => pair,
            None => (
                arg,
                iter.next()
                    .filter(|v| !v.starts_with("--"))
                    .ok_or_else(|| format!("missing value for {arg}"))?,
            ),
        };
        match name {
            "--probe" => {
                let (key, imports) = value
                    .split_once('=')
                    .ok_or("probe must look like NAME=IMPORT[,IMPORT]")?;
                if key == "kproof" || !matches(key, r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,79}") {
                    return Err("invalid probe name".into());
                }
                let imports: Vec<_> = imports.split(',').map(str::trim).collect();
                if !imports
                    .iter()
                    .all(|s| matches(s, r"[a-zA-Z][a-zA-Z0-9_]*(?:\.[a-zA-Z][a-zA-Z0-9_]*)*"))
                {
                    return Err(format!("invalid probe import of {key}"));
                }
                if probes.insert(key, imports).is_some() {
                    return Err(format!("duplicate probe name {key}"));
                }
            }
            "--digest" => {
                let (arch, digest) = value.split_once('=').ok_or("expected ARCH=HEX")?;
                let digest = digest.strip_prefix("sha256:").unwrap_or(digest);
                if !matches!(arch, "amd64" | "arm64") || !matches(digest, "[a-f0-9]{64}") {
                    return Err("invalid architecture or digest".into());
                }
                if digests.insert(arch, format!("sha256:{digest}")).is_some() {
                    return Err(format!("duplicate digest for arch {arch}"));
                }
            }
            "--out-dir"
            | "--lean-toolchain"
            | "--lake-manifest-sha256"
            | "--dockerfile-sha256"
            | "--project-revision"
            | "--goldbach-commit"
            | "--baseline-kind"
            | "--l1"
            | "--l2"
            | "--modules"
            | "--runtime-tier"
            | "--session-seconds" => {
                fields.insert(name, value);
            }
            _ => return Err(format!("unknown option {name}")),
        }
    }
    let get = |key: &str| fields.get(key).copied();
    let out = get("--out-dir")
        .filter(|s| !s.is_empty())
        .ok_or("missing --out-dir")?;
    let toolchain = get("--lean-toolchain")
        .filter(|s| matches(s, r"leanprover/lean4:v[0-9]+\.[0-9]+\.[0-9]+(?:-rc[0-9]+)?"))
        .ok_or("invalid lean toolchain")?;
    let lake = get("--lake-manifest-sha256")
        .filter(|s| matches(s, "[a-f0-9]{64}"))
        .ok_or("invalid lake manifest sha256")?;
    let revision = get("--project-revision")
        .or_else(|| get("--goldbach-commit"))
        .filter(|s| matches(s, "[a-f0-9]{40}"))
        .ok_or("invalid project revision")?;
    let kind = get("--baseline-kind").unwrap_or("project");
    let tier = get("--runtime-tier").unwrap_or("basic");
    if !matches!(kind, "project" | "goldbach") || !matches!(tier, "basic" | "heavy") {
        return Err("invalid baseline kind or runtime tier".into());
    }
    let session = get("--session-seconds")
        .unwrap_or("3600")
        .parse::<u32>()
        .ok()
        .filter(|s| (60..=86400).contains(s))
        .ok_or("session_seconds must be between 60 and 86400")?;
    if probes.is_empty() {
        return Err("baselines need at least one --probe".into());
    }
    let mut images = BTreeMap::new();
    for role in ["l1", "l2", "modules"] {
        if let Some(image) = get(&format!("--{role}")) {
            if !matches(image, r"[a-z0-9][a-z0-9./:_-]{0,254}@sha256:[a-f0-9]{64}") {
                return Err(format!("invalid {role} image"));
            }
            images.insert(role, image);
        }
    }
    if !images.contains_key("l1") {
        return Err("missing --l1".into());
    }
    let baseline =
        json!({"lake_manifest_sha256":lake,"lean_toolchain":toolchain,"project_revision":revision});
    let mut policy = json!({"baseline":baseline,"probes":probes});
    let id = format!("{:x}", Sha256::digest(policy.to_string().as_bytes()));
    policy["session_seconds"] = json!(session);
    let runtime = json!({"backend":"lean","baseline_id":id,"images":images,"lean_toolchain":toolchain,"tier":tier});
    let mut summary=format!("## Verifier image hand-off\n\n| field | value |\n| :--- | :--- |\n| baseline kind | `{kind}` |\n| baseline_id | `{id}` |\n| lean toolchain | `{toolchain}` |\n| project revision | `{revision}` |\n| lake manifest sha256 | `{lake}` |\n| runtime tier | `{tier}` |\n");
    if let Some(file) = get("--dockerfile-sha256") {
        if !matches(file, "[a-f0-9]{64}") {
            return Err("invalid Dockerfile sha256".into());
        }
        summary += &format!("| dockerfile sha256 | `{file}` |\n");
    }
    let rendered = probes
        .iter()
        .map(|(key, items)| format!("`{key}`=[{}]", items.join(", ")))
        .collect::<Vec<_>>()
        .join(", ");
    summary += &format!("| probes | {rendered} |\n\n| role | image |\n| :--- | :--- |\n");
    for (role, image) in images {
        summary += &format!("| {role} | `{image}` |\n");
    }
    summary+="\nThe digests above are hand-off metadata only. The Worker runs inside the\nimage and never receives a digest in its argv; authorization comes from the\nreported tier plus the admission probes.\n";
    if !digests.is_empty() {
        summary += "\n| arch | digest |\n| :--- | :--- |\n";
    }
    for (arch, digest) in &digests {
        summary += &format!("| {arch} | `{digest}` |\n");
    }
    Ok((out.into(), runtime, policy, json!(digests), summary))
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.iter().any(|s| matches!(s.as_str(), "--help" | "-h")) {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let (out, runtime, policy, digests, summary) = match build(args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("image-manifest: {e}");
            return ExitCode::from(2);
        }
    };
    let dir = Path::new(&out);
    let files = [
        dir.join("runtime.json"),
        dir.join("admission-policy.json"),
        dir.join("summary.md"),
    ];
    let write = || -> std::io::Result<()> {
        fs::create_dir_all(dir)?;
        for (path, obj) in files.iter().zip([&runtime, &policy]) {
            fs::write(path, serde_json::to_string_pretty(obj)? + "\n")?;
        }
        fs::write(&files[2], summary)
    };
    if let Err(error) = write() {
        eprintln!("image-manifest: {error}");
        return ExitCode::FAILURE;
    }
    println!(
        "{}",
        json!({"runtime":files[0],"policy":files[1],"summary":files[2],"baseline_id":runtime["baseline_id"],"digests":digests})
    );
    ExitCode::SUCCESS
}
