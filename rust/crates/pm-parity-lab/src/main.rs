//! Offline CLI for `pm-parity-lab` (#725).
//!
//! Replaces the retired Python probe script with a dependency-free Rust binary:
//! single candidate runs, batch runs with an `index.json`, pinned toolkit
//! catalog export, and a segmented-sieve benchmark command.

use pm_parity_lab::anti_cheat::{run_anti_cheat_suite, write_anti_cheat_artifacts};
use pm_parity_lab::benchmarks_v11::write_v11_benchmark_artifacts;
use pm_parity_lab::calibration::{validate_split_config, FrozenHoldout};
use pm_parity_lab::json::Json;
use pm_parity_lab::loop_runner::{run_loop, LoopRequest};
use pm_parity_lab::probe_bridge::{
    run_bridged_experiment, run_experiment_c, write_experiment_artifacts,
    write_experiment_c_artifacts, ExperimentCConfig, EXPERIMENT_C_LARGE_N, EXPERIMENT_C_TOP_K,
};
use pm_parity_lab::probes::{
    batch_catalog_payload, load_candidate_file, run_probe_with_source, validate_probe_bounds,
    MIN_PROBE_EVEN_N, REFERENCE_KIT_ID,
};
use pm_parity_lab::provenance::{
    engine_source_sha256, source_sha256_for_bytes, validate_catalog_pins,
};
use pm_parity_lab::sieve::{Deadline, Tables, MAX_SUPPORTED_N, MAX_TIMEOUT_SECS};
use pm_parity_lab::{DataSplit, LabError, LabResult};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

const USAGE: &str = "\
pm-parity-lab — dependency-free offline parity research engine (#725)

USAGE:
  pm-parity-lab <candidate.json> [FLAGS]
  pm-parity-lab run <candidate.json> [FLAGS]
  pm-parity-lab --batch-dir <DIR> --out-dir <DIR> [FLAGS]
  pm-parity-lab bench [--n <LIMIT>] [--max-n <LIMIT>] [--timeout-secs <SECS>]
  pm-parity-lab run-loop [--profile <reflection|success>] [--rounds <N>] [--budget <N>]
  pm-parity-lab run-experiment-b [--out-dir <DIR>] [--prefix <NAME>] [--timeout-secs <SECS>]
  pm-parity-lab run-v11-benchmarks --seed <u64> --out-dir <DIR>
  pm-parity-lab run-experiment-c --out-dir <DIR> [--prefix <NAME>] [--seed <u64>]
                                 [--top-k <N>] [--large-n <N>] [--skip-large-scale]
                                 [--timeout-secs <SECS>]
  pm-parity-lab run-anti-cheat --out-dir <DIR> [--prefix <NAME>]

FLAGS:
  --out <FILE>             write deterministic JSON report
  --catalog-out <FILE>     write pinned toolkit catalog JSON
  --revision <40-hex>      pinned ProofMesh Git revision for --catalog-out
  --lean-toolchain <NAME>  pinned Lean toolchain for --catalog-out
  --mathlib-rev <40-hex>   pinned Mathlib revision for --catalog-out
  --batch-dir <DIR>        run 1..=32 *.json probe candidates from DIR
  --out-dir <DIR>          batch output directory
  --timeout-secs <SECS>    per-probe deadline in 1..=600 (default 120)
  --max-n <LIMIT>          validated sieve ceiling <= 100000000 (default 100000000)
  --split <explore|holdout>  data split (default explore)
  --frozen-configs <FILE>  holdout allow-list of frozen config_sha256 lines
  --source <FILE>          optional source artifact hashed as source_sha256
  --reference-signature <FILE>  override the reference kit signature file
  --help                    print this help

run-experiment-b runs the real probe-to-loop_runner bridge: a frozen search
split (N in {10000,10002,10004,100000,100002,100004}) selects a candidate and
freezes its config_sha256, then an independent holdout split (N in
{500000,500002,500004,999996,999998,1000000,5000000,5000002,5000004}) is
evaluated.  With --out-dir it writes <prefix>_raw.json, <prefix>_canonical.json,
<prefix>_rows.jsonl and <prefix>_hashes.txt (default prefix experiment_b_bridged);
otherwise the raw JSON is printed.

run-v11-benchmarks runs the four engine-v1.1 known-answer benchmarks plus the
>=1e5 candidate throughput enumeration and writes r4_v11_benchmarks_raw.json,
r4_v11_benchmarks_canonical.json and r4_v11_benchmarks_hashes.txt into DIR.

run-experiment-c runs engine v1.2 Experiment C: CEGIS v1.2 separation loop and
six-representation pairing audit, >=500 deduplicated dynamic-grammar candidates
scored on the frozen search split, frozen Top-10 config_sha256 digests, blind
six-point holdout with Liouville-reversal / endpoint / small-prime controls and
a single large-scale champion check.  Writes <prefix>_raw.json,
<prefix>_canonical.json, <prefix>_rows.jsonl and <prefix>_hashes.txt into DIR
(default prefix experiment_c).

run-anti-cheat runs the five-class anti-cheat calibration suite (100% detection,
0% false pass) and writes r5_anti_cheat_raw.json, r5_anti_cheat_canonical.json,
r5_anti_cheat_rows.jsonl and r5_anti_cheat_hashes.txt into DIR.  A failed
detection or false pass makes the command exit non-zero after writing the
artifacts.
";

#[derive(Debug)]
struct CliOptions {
    candidate: Option<PathBuf>,
    batch_dir: Option<PathBuf>,
    out_dir: Option<PathBuf>,
    timeout_secs: u64,
    max_n: u32,
    out: Option<PathBuf>,
    catalog_out: Option<PathBuf>,
    revision: Option<String>,
    lean_toolchain: Option<String>,
    mathlib_rev: Option<String>,
    split: DataSplit,
    frozen_configs: Option<PathBuf>,
    source: Option<PathBuf>,
    reference_signature: Option<PathBuf>,
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            candidate: None,
            batch_dir: None,
            out_dir: None,
            timeout_secs: 120,
            max_n: MAX_SUPPORTED_N,
            out: None,
            catalog_out: None,
            revision: None,
            lean_toolchain: None,
            mathlib_rev: None,
            split: DataSplit::Explore,
            frozen_configs: None,
            source: None,
            reference_signature: None,
        }
    }
}

fn parse_options(args: &[String]) -> LabResult<CliOptions> {
    let mut options = CliOptions::default();
    let mut index = 0;
    while index < args.len() {
        let argument = args[index].as_str();
        let mut next_value = |flag: &str| -> LabResult<String> {
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| LabError::Invalid(format!("{flag} requires a value")))
        };
        match argument {
            "--batch-dir" => options.batch_dir = Some(PathBuf::from(next_value(argument)?)),
            "--out-dir" => options.out_dir = Some(PathBuf::from(next_value(argument)?)),
            "--out" => options.out = Some(PathBuf::from(next_value(argument)?)),
            "--catalog-out" => options.catalog_out = Some(PathBuf::from(next_value(argument)?)),
            "--revision" => options.revision = Some(next_value(argument)?),
            "--lean-toolchain" => options.lean_toolchain = Some(next_value(argument)?),
            "--mathlib-rev" => options.mathlib_rev = Some(next_value(argument)?),
            "--timeout" | "--timeout-secs" => {
                let raw = next_value(argument)?;
                options.timeout_secs = raw
                    .parse::<u64>()
                    .map_err(|_| LabError::Invalid(format!("timeout must be an integer: {raw}")))?;
            }
            "--max-n" => {
                let raw = next_value(argument)?;
                options.max_n = raw
                    .parse::<u32>()
                    .map_err(|_| LabError::Invalid(format!("max-n must be an integer: {raw}")))?;
            }
            "--split" => options.split = DataSplit::parse(&next_value(argument)?)?,
            "--frozen-configs" => {
                options.frozen_configs = Some(PathBuf::from(next_value(argument)?))
            }
            "--source" => options.source = Some(PathBuf::from(next_value(argument)?)),
            "--reference-signature" => {
                options.reference_signature = Some(PathBuf::from(next_value(argument)?))
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            other if other.starts_with('-') => {
                return Err(LabError::Invalid(format!("unknown flag {other}")));
            }
            positional => {
                if options.candidate.is_some() {
                    return Err(LabError::Invalid(format!(
                        "unexpected extra positional argument {positional}"
                    )));
                }
                options.candidate = Some(PathBuf::from(positional));
            }
        }
        index += 1;
    }
    validate_options(&options)?;
    Ok(options)
}

fn validate_options(options: &CliOptions) -> LabResult<()> {
    if !(1..=MAX_TIMEOUT_SECS).contains(&options.timeout_secs) {
        return Err(LabError::Invalid(format!(
            "timeout-secs must be in 1..={MAX_TIMEOUT_SECS}"
        )));
    }
    if !(MIN_PROBE_EVEN_N..=MAX_SUPPORTED_N).contains(&options.max_n) {
        return Err(LabError::Invalid(format!(
            "max-n must be in {MIN_PROBE_EVEN_N}..={MAX_SUPPORTED_N}"
        )));
    }
    if options.catalog_out.is_some() {
        validate_catalog_pins(
            options.revision.as_deref(),
            options.lean_toolchain.as_deref(),
            options.mathlib_rev.as_deref(),
        )?;
    } else if options.revision.is_some()
        || options.lean_toolchain.is_some()
        || options.mathlib_rev.is_some()
    {
        return Err(LabError::Invalid(
            "catalog pins require --catalog-out".into(),
        ));
    }
    if options.batch_dir.is_some()
        && (options.candidate.is_some() || options.out_dir.is_none() || options.out.is_some())
    {
        return Err(LabError::Invalid(
            "batch mode requires --batch-dir and --out-dir (and forbids candidate/--out)".into(),
        ));
    }
    Ok(())
}

fn source_digest(options: &CliOptions) -> LabResult<String> {
    match &options.source {
        Some(path) => {
            let bytes = fs::read(path)
                .map_err(|error| LabError::Io(format!("source {}: {error}", path.display())))?;
            Ok(source_sha256_for_bytes(&bytes))
        }
        None => Ok(engine_source_sha256()),
    }
}

fn load_holdout(options: &CliOptions) -> LabResult<Option<FrozenHoldout>> {
    match &options.frozen_configs {
        Some(path) => Ok(Some(FrozenHoldout::from_file(path)?)),
        None => Ok(None),
    }
}

fn absolute_clean(path: &Path) -> PathBuf {
    let base = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut out = PathBuf::new();
    for component in base.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn write_text_file(path: &Path, text: &str) -> LabResult<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(path, text)?;
    Ok(())
}

fn read_reference_signature(options: &CliOptions) -> LabResult<String> {
    let relative = Path::new("docs/research/short2_finite_variance_transfer.signature");
    let path = if let Some(path) = &options.reference_signature {
        path.clone()
    } else {
        let mut candidates = Vec::new();
        if let Ok(mut dir) = std::env::current_dir() {
            loop {
                let candidate = dir.join(relative);
                if candidate.is_file() {
                    candidates.push(candidate);
                    break;
                }
                if !dir.pop() {
                    break;
                }
            }
        }
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        for ancestor in manifest.ancestors() {
            let candidate = ancestor.join(relative);
            if candidate.is_file() {
                candidates.push(candidate);
                break;
            }
        }
        candidates.into_iter().next().ok_or_else(|| {
            LabError::Io(
                "reference kit signature not found relative to the working directory; pass --reference-signature".into(),
            )
        })?
    };
    fs::read_to_string(&path).map_err(|error| {
        LabError::Io(format!(
            "reference kit signature {}: {error}",
            path.display()
        ))
    })
}

fn legacy_schema_version(path: &Path) -> Option<i64> {
    let text = fs::read_to_string(path).ok()?;
    let value = Json::parse(&text).ok()?;
    let schema = value.get("schema_version").and_then(Json::as_i64)?;
    if schema == 1 {
        Some(schema)
    } else {
        None
    }
}

fn report_relative_out_path(out_dir: &Path, stem: &str) -> PathBuf {
    out_dir.join(format!("{stem}.report.json"))
}

fn run_batch(options: &CliOptions) -> LabResult<()> {
    let batch_dir = options
        .batch_dir
        .as_ref()
        .ok_or_else(|| LabError::Invalid("batch-dir is required".into()))?;
    let out_dir = options
        .out_dir
        .as_ref()
        .ok_or_else(|| LabError::Invalid("out-dir is required".into()))?;
    if !batch_dir.is_dir() {
        return Err(LabError::Invalid(format!(
            "batch-dir is not a directory: {}",
            batch_dir.display()
        )));
    }
    let catalog_abs = options
        .catalog_out
        .as_ref()
        .map(|path| absolute_clean(path));
    let mut candidates: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(batch_dir)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => return Err(LabError::Io(error.to_string())),
        };
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        if !name.ends_with(".json") || name.ends_with(".report.json") || name == "index.json" {
            continue;
        }
        if catalog_abs
            .as_ref()
            .is_some_and(|catalog| absolute_clean(&path) == *catalog)
        {
            continue;
        }
        candidates.push(path);
    }
    candidates.sort();
    if candidates.is_empty() || candidates.len() > 32 {
        return Err(LabError::Invalid(
            "batch must contain 1..=32 JSON candidates".into(),
        ));
    }
    fs::create_dir_all(out_dir)?;
    let source_sha = source_digest(options)?;
    let holdout = load_holdout(options)?;
    let mut index: Vec<Json> = Vec::new();
    let mut batch_reports: Vec<(Json, Option<PathBuf>)> = Vec::new();
    let mut seen_ids = BTreeSet::from([REFERENCE_KIT_ID.to_string()]);
    for path in candidates {
        let file_name = path
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_default();
        if let Some(schema_version) = legacy_schema_version(&path) {
            index.push(Json::object(vec![
                ("file", Json::String(file_name)),
                ("skipped", Json::Bool(true)),
                ("schema_version", Json::Int(schema_version)),
                (
                    "reason",
                    Json::String("legacy_schema_version_1".to_string()),
                ),
            ]));
            continue;
        }
        let outcome = (|| -> LabResult<Json> {
            let spec = load_candidate_file(&path)?;
            validate_probe_bounds(&spec, options.max_n)?;
            validate_split_config(options.split, &spec.config_sha256, holdout.as_ref())?;
            if seen_ids.contains(&spec.id) {
                return Err(LabError::Invalid(
                    "duplicate candidate_id in batch catalog".into(),
                ));
            }
            let deadline = Deadline::from_duration(Duration::from_secs(options.timeout_secs));
            let report =
                run_probe_with_source(&spec, options.max_n, options.split, &source_sha, &deadline)?;
            let stem = path
                .file_stem()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_default();
            let report_file = report_relative_out_path(out_dir, &stem);
            fs::write(&report_file, report.to_pretty_sorted_string() + "\n")?;
            let rel_path = if report_file.is_absolute()
                || report_file
                    .components()
                    .any(|c| matches!(c, Component::ParentDir))
            {
                None
            } else {
                Some(report_file.clone())
            };
            batch_reports.push((report.clone(), rel_path));
            seen_ids.insert(spec.id.clone());
            Ok(Json::object(vec![
                ("id", Json::String(spec.id.clone())),
                (
                    "probe_type",
                    Json::String(spec.probe_type.as_str().to_string()),
                ),
                (
                    "rough_control_verdict",
                    Json::String(
                        report
                            .get("rough_control_verdict")
                            .and_then(Json::as_str)
                            .unwrap_or("negative_finding")
                            .to_string(),
                    ),
                ),
                ("config_sha256", Json::String(spec.config_sha256.clone())),
                ("report", Json::String(format!("{stem}.report.json"))),
            ]))
        })();
        match outcome {
            Ok(item) => index.push(item),
            Err(error) => index.push(Json::object(vec![
                ("file", Json::String(file_name)),
                ("error", Json::String(error.to_string())),
            ])),
        }
    }
    write_text_file(
        &out_dir.join("index.json"),
        &(Json::Array(index.clone()).to_pretty_sorted_string() + "\n"),
    )?;
    if let Some(catalog_out) = &options.catalog_out {
        let signature = read_reference_signature(options)?;
        let report_refs: Vec<(&Json, Option<&Path>)> = batch_reports
            .iter()
            .map(|(report, path)| (report, path.as_deref()))
            .collect();
        let catalog = batch_catalog_payload(
            &report_refs,
            options.revision.as_deref(),
            options.lean_toolchain.as_deref(),
            options.mathlib_rev.as_deref(),
            Some(&signature),
        )?;
        write_text_file(catalog_out, &(catalog.to_pretty_sorted_string() + "\n"))?;
    }
    println!("{}", Json::Array(index).to_pretty_sorted_string());
    Ok(())
}

fn run_single(options: &CliOptions) -> LabResult<()> {
    let candidate = options
        .candidate
        .as_ref()
        .ok_or_else(|| LabError::Invalid("candidate JSON required".into()))?;
    let holdout = load_holdout(options)?;
    let spec = load_candidate_file(candidate)?;
    validate_probe_bounds(&spec, options.max_n)?;
    validate_split_config(options.split, &spec.config_sha256, holdout.as_ref())?;
    let source_sha = source_digest(options)?;
    let deadline = Deadline::from_duration(Duration::from_secs(options.timeout_secs));
    let report =
        run_probe_with_source(&spec, options.max_n, options.split, &source_sha, &deadline)?;
    let rendered = report.to_pretty_sorted_string() + "\n";
    match &options.out {
        Some(path) => write_text_file(path, &rendered)?,
        None => print!("{rendered}"),
    }
    if let Some(catalog_out) = &options.catalog_out {
        let signature = read_reference_signature(options)?;
        let report_path = options.out.as_deref().filter(|path| {
            !path.is_absolute() && !path.components().any(|c| matches!(c, Component::ParentDir))
        });
        let report_refs = [(&report, report_path)];
        let catalog = batch_catalog_payload(
            &report_refs,
            options.revision.as_deref(),
            options.lean_toolchain.as_deref(),
            options.mathlib_rev.as_deref(),
            Some(&signature),
        )?;
        write_text_file(catalog_out, &(catalog.to_pretty_sorted_string() + "\n"))?;
    }
    Ok(())
}

fn run_bench(args: &[String]) -> LabResult<()> {
    let mut limit: u32 = 10_000_000;
    let mut max_n: u32 = MAX_SUPPORTED_N;
    let mut timeout_secs: u64 = 120;
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        let mut value = || -> LabResult<String> {
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| LabError::Invalid(format!("{flag} requires a value")))
        };
        match flag {
            "--n" => {
                let raw = value()?;
                limit = raw
                    .parse::<u32>()
                    .map_err(|_| LabError::Invalid(format!("n must be an integer: {raw}")))?;
            }
            "--max-n" => {
                let raw = value()?;
                max_n = raw
                    .parse::<u32>()
                    .map_err(|_| LabError::Invalid(format!("max-n must be an integer: {raw}")))?;
            }
            "--timeout-secs" => {
                let raw = value()?;
                timeout_secs = raw.parse::<u64>().map_err(|_| {
                    LabError::Invalid(format!("timeout-secs must be an integer: {raw}"))
                })?;
            }
            other => return Err(LabError::Invalid(format!("unknown bench flag {other}"))),
        }
        index += 1;
    }
    if !(1..=MAX_TIMEOUT_SECS).contains(&timeout_secs) {
        return Err(LabError::Invalid(format!(
            "timeout-secs must be in 1..={MAX_TIMEOUT_SECS}"
        )));
    }
    if !(MIN_PROBE_EVEN_N..=MAX_SUPPORTED_N).contains(&max_n) || limit > max_n {
        return Err(LabError::Invalid(
            "bench n must be <= max-n <= 100000000".into(),
        ));
    }
    let deadline = Deadline::from_duration(Duration::from_secs(timeout_secs));
    let started = Instant::now();
    let tables = Tables::build(limit, &deadline)?;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let output = Json::object(vec![
        ("n", Json::Int(limit as i64)),
        ("elapsed_ms", Json::Float(elapsed_ms)),
        ("prime_count", Json::Int(tables.prime_count() as i64)),
        ("table_bytes", Json::Int(tables.table_bytes() as i64)),
        ("lambda_bytes", Json::Int(limit as i64 + 1)),
        ("spf_bytes", Json::Int((limit as i64 + 1) * 2)),
        ("fingerprint", Json::String(tables.fingerprint())),
    ]);
    println!("{}", output.to_pretty_sorted_string());
    Ok(())
}

fn run_loop_cli(args: &[String]) -> LabResult<()> {
    let mut profile = "reflection".to_string();
    let mut rounds: Option<usize> = None;
    let mut budget: Option<usize> = None;
    let mut max_depth: Option<usize> = None;
    let mut dual_target: Option<String> = None;
    let mut scan_n: Option<u32> = None;
    let mut out: Option<PathBuf> = None;
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        let mut value = || -> LabResult<String> {
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| LabError::Invalid(format!("{flag} requires a value")))
        };
        match flag {
            "--profile" => profile = value()?,
            "--rounds" => {
                let raw = value()?;
                rounds =
                    Some(raw.parse::<usize>().map_err(|_| {
                        LabError::Invalid(format!("rounds must be an integer: {raw}"))
                    })?);
            }
            "--budget" => {
                let raw = value()?;
                budget =
                    Some(raw.parse::<usize>().map_err(|_| {
                        LabError::Invalid(format!("budget must be an integer: {raw}"))
                    })?);
            }
            "--max-depth" => {
                let raw = value()?;
                max_depth = Some(raw.parse::<usize>().map_err(|_| {
                    LabError::Invalid(format!("max-depth must be an integer: {raw}"))
                })?);
            }
            "--dual-target" => dual_target = Some(value()?),
            "--scan-n" => {
                let raw = value()?;
                scan_n =
                    Some(raw.parse::<u32>().map_err(|_| {
                        LabError::Invalid(format!("scan-n must be an integer: {raw}"))
                    })?);
            }
            "--out" => out = Some(PathBuf::from(value()?)),
            other => return Err(LabError::Invalid(format!("unknown run-loop flag {other}"))),
        }
        index += 1;
    }
    let mut request = match profile.as_str() {
        "reflection" => LoopRequest::reflection_default(),
        "success" => LoopRequest::success_default(),
        other => {
            return Err(LabError::Invalid(format!(
                "profile must be reflection or success, got {other}"
            )))
        }
    };
    if let Some(rounds) = rounds {
        request.rounds = rounds;
    }
    if let Some(budget) = budget {
        request.budget = budget;
    }
    if let Some(max_depth) = max_depth {
        request.max_depth = max_depth;
    }
    if let Some(dual_target) = dual_target {
        request.dual_target_domain = dual_target;
    }
    if let Some(scan_n) = scan_n {
        request.scan_n = scan_n;
    }
    let report = run_loop(&request)?;
    let rendered = report.to_json().to_pretty_sorted_string();
    match out {
        Some(path) => write_text_file(&path, &(rendered + "\n"))?,
        None => println!("{rendered}"),
    }
    Ok(())
}

fn run_experiment_b_cli(args: &[String]) -> LabResult<()> {
    let mut out_dir: Option<PathBuf> = None;
    let mut prefix = "experiment_b_bridged".to_string();
    let mut timeout_secs: u64 = 300;
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        let mut value = || -> LabResult<String> {
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| LabError::Invalid(format!("{flag} requires a value")))
        };
        match flag {
            "--out-dir" => out_dir = Some(PathBuf::from(value()?)),
            "--prefix" => prefix = value()?,
            "--timeout-secs" => {
                let raw = value()?;
                timeout_secs = raw.parse::<u64>().map_err(|_| {
                    LabError::Invalid(format!("timeout-secs must be an integer: {raw}"))
                })?;
            }
            other => {
                return Err(LabError::Invalid(format!(
                    "unknown run-experiment-b flag {other}"
                )))
            }
        }
        index += 1;
    }
    if !(1..=MAX_TIMEOUT_SECS).contains(&timeout_secs) {
        return Err(LabError::Invalid(format!(
            "timeout-secs must be in 1..={MAX_TIMEOUT_SECS}"
        )));
    }
    if prefix.is_empty()
        || !prefix
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(LabError::Invalid(
            "prefix must be non-empty ASCII alphanumeric, '_' or '-'".into(),
        ));
    }
    let deadline = Deadline::from_duration(Duration::from_secs(timeout_secs));
    let raw = run_bridged_experiment(&deadline)?;
    match out_dir {
        Some(dir) => {
            let (artifacts, paths) = write_experiment_artifacts(&raw, &dir, &prefix)?;
            let holdout = raw.get("holdout");
            let winner = holdout.and_then(|section| section.get("winner"));
            let summary = Json::object(vec![
                (
                    "experiment",
                    Json::String("B_bridged_probe_to_loop_runner".to_string()),
                ),
                (
                    "winner_candidate_id",
                    winner
                        .and_then(|item| item.get("id"))
                        .cloned()
                        .unwrap_or(Json::Null),
                ),
                (
                    "winner_config_sha256",
                    winner
                        .and_then(|item| item.get("config_sha256"))
                        .cloned()
                        .unwrap_or(Json::Null),
                ),
                (
                    "holdout_verdict",
                    holdout
                        .and_then(|section| section.get("verdict"))
                        .cloned()
                        .unwrap_or(Json::Null),
                ),
                (
                    "holdout_mean_difference",
                    holdout
                        .and_then(|section| section.get("holdout_mean_difference"))
                        .cloned()
                        .unwrap_or(Json::Null),
                ),
                ("calibration_mode", Json::Bool(false)),
                (
                    "canonical_sha256",
                    Json::String(artifacts.canonical_sha256.clone()),
                ),
                (
                    "files",
                    Json::Array(
                        paths
                            .iter()
                            .map(|path| {
                                Json::String(
                                    path.file_name()
                                        .map(|name| name.to_string_lossy().into_owned())
                                        .unwrap_or_default(),
                                )
                            })
                            .collect(),
                    ),
                ),
            ]);
            println!("{}", summary.to_pretty_sorted_string());
        }
        None => println!("{}", raw.to_pretty_sorted_string()),
    }
    Ok(())
}

fn run_v11_benchmarks_cli(args: &[String]) -> LabResult<()> {
    let mut seed: Option<u64> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        let mut value = || -> LabResult<String> {
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| LabError::Invalid(format!("{flag} requires a value")))
        };
        match flag {
            "--seed" => {
                let raw = value()?;
                seed = Some(raw.parse::<u64>().map_err(|_| {
                    LabError::Invalid(format!("seed must be an unsigned 64-bit integer: {raw}"))
                })?);
            }
            "--out-dir" => out_dir = Some(PathBuf::from(value()?)),
            other => {
                return Err(LabError::Invalid(format!(
                    "unknown run-v11-benchmarks flag {other}"
                )))
            }
        }
        index += 1;
    }
    let seed =
        seed.ok_or_else(|| LabError::Invalid("run-v11-benchmarks requires --seed <u64>".into()))?;
    let out_dir = out_dir
        .ok_or_else(|| LabError::Invalid("run-v11-benchmarks requires --out-dir <dir>".into()))?;
    let artifacts = write_v11_benchmark_artifacts(&out_dir, seed)?;
    let mut summary = artifacts.summary_json();
    summary.set("out_dir", Json::String(out_dir.display().to_string()));
    println!("{}", summary.to_pretty_sorted_string());
    if !artifacts.all_passed {
        return Err(LabError::Invalid(
            "v1.1 benchmark suite reported a failing benchmark".into(),
        ));
    }
    Ok(())
}

fn run_experiment_c_cli(args: &[String]) -> LabResult<()> {
    let mut out_dir: Option<PathBuf> = None;
    let mut prefix = "experiment_c".to_string();
    let mut seed: u64 = 725;
    let mut timeout_secs: u64 = 600;
    let mut top_k: usize = EXPERIMENT_C_TOP_K;
    let mut large_n: Option<u32> = Some(EXPERIMENT_C_LARGE_N);
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        let mut value = || -> LabResult<String> {
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| LabError::Invalid(format!("{flag} requires a value")))
        };
        match flag {
            "--out-dir" => out_dir = Some(PathBuf::from(value()?)),
            "--prefix" => prefix = value()?,
            "--seed" => {
                let raw = value()?;
                seed = raw.parse::<u64>().map_err(|_| {
                    LabError::Invalid(format!("seed must be an unsigned 64-bit integer: {raw}"))
                })?;
            }
            "--top-k" => {
                let raw = value()?;
                top_k = raw
                    .parse::<usize>()
                    .map_err(|_| LabError::Invalid(format!("top-k must be an integer: {raw}")))?;
            }
            "--large-n" => {
                let raw = value()?;
                large_n = Some(raw.parse::<u32>().map_err(|_| {
                    LabError::Invalid(format!("large-n must be an integer: {raw}"))
                })?);
            }
            "--skip-large-scale" => large_n = None,
            "--timeout-secs" => {
                let raw = value()?;
                timeout_secs = raw.parse::<u64>().map_err(|_| {
                    LabError::Invalid(format!("timeout-secs must be an integer: {raw}"))
                })?;
            }
            other => {
                return Err(LabError::Invalid(format!(
                    "unknown run-experiment-c flag {other}"
                )))
            }
        }
        index += 1;
    }
    let out_dir = out_dir
        .ok_or_else(|| LabError::Invalid("run-experiment-c requires --out-dir <DIR>".into()))?;
    if !(1..=MAX_TIMEOUT_SECS).contains(&timeout_secs) {
        return Err(LabError::Invalid(format!(
            "timeout-secs must be in 1..={MAX_TIMEOUT_SECS}"
        )));
    }
    let mut config = ExperimentCConfig::full(seed);
    config.top_k = top_k;
    config.large_n = large_n;
    let deadline = Deadline::from_duration(Duration::from_secs(timeout_secs));
    let outcome = run_experiment_c(&config, &deadline)?;
    let (artifacts, paths) = write_experiment_c_artifacts(&outcome, &out_dir, &prefix)?;
    let raw = &outcome.raw;
    let summary = Json::object(vec![
        (
            "schema",
            Json::String("pm-parity-lab-experiment-c-summary".to_string()),
        ),
        (
            "experiment",
            raw.get("experiment").cloned().unwrap_or(Json::Null),
        ),
        (
            "engine_version",
            raw.get("engine_version").cloned().unwrap_or(Json::Null),
        ),
        ("seed", Json::String(seed.to_string())),
        ("status", raw.get("status").cloned().unwrap_or(Json::Null)),
        ("funnel", raw.get("funnel").cloned().unwrap_or(Json::Null)),
        (
            "canonical_sha256",
            Json::String(artifacts.canonical_sha256.clone()),
        ),
        ("out_dir", Json::String(out_dir.display().to_string())),
        (
            "files",
            Json::Array(
                paths
                    .iter()
                    .map(|path| {
                        Json::String(
                            path.file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_default(),
                        )
                    })
                    .collect(),
            ),
        ),
    ]);
    println!("{}", summary.to_pretty_sorted_string());
    let funnel = raw.get("funnel").cloned().unwrap_or(Json::Null);
    let count = |key: &str| -> Option<i64> { funnel.get(key).and_then(Json::as_i64) };
    let unique_ok = count("candidates_unique").is_some_and(|value| value >= 500);
    let top_k_ok = count("top_k_frozen").is_some_and(|value| value >= 2);
    let holdout_ok = count("holdout_rows_evaluated").is_some_and(|value| value >= 12);
    let large_ok = match config.large_n {
        Some(_) => {
            raw.get("large_scale")
                .and_then(|section| section.get("evaluated"))
                .and_then(Json::as_bool)
                == Some(true)
        }
        None => true,
    };
    if !(unique_ok && top_k_ok && holdout_ok && large_ok) {
        return Err(LabError::Invalid(
            "Experiment C completed but its frozen funnel or large-scale check is incomplete"
                .into(),
        ));
    }
    Ok(())
}

fn run_anti_cheat_cli(args: &[String]) -> LabResult<()> {
    let mut out_dir: Option<PathBuf> = None;
    let mut prefix = "r5_anti_cheat".to_string();
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        let mut value = || -> LabResult<String> {
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| LabError::Invalid(format!("{flag} requires a value")))
        };
        match flag {
            "--out-dir" => out_dir = Some(PathBuf::from(value()?)),
            "--prefix" => prefix = value()?,
            other => {
                return Err(LabError::Invalid(format!(
                    "unknown run-anti-cheat flag {other}"
                )))
            }
        }
        index += 1;
    }
    let out_dir = out_dir
        .ok_or_else(|| LabError::Invalid("run-anti-cheat requires --out-dir <DIR>".into()))?;
    let deadline = Deadline::from_duration(Duration::from_secs(MAX_TIMEOUT_SECS));
    let report = run_anti_cheat_suite(&deadline)?;
    let (artifacts, paths) = write_anti_cheat_artifacts(&report, &out_dir, &prefix)?;
    let raw = &report.raw;
    let summary = Json::object(vec![
        (
            "schema",
            Json::String("pm-parity-lab-anti-cheat-summary".to_string()),
        ),
        (
            "suite_version",
            raw.get("suite_version").cloned().unwrap_or(Json::Null),
        ),
        (
            "fixtures",
            raw.get("fixtures").cloned().unwrap_or(Json::Null),
        ),
        (
            "detected",
            raw.get("detected").cloned().unwrap_or(Json::Null),
        ),
        (
            "detection_rate_ppm",
            raw.get("detection_rate_ppm").cloned().unwrap_or(Json::Null),
        ),
        (
            "false_pass_count",
            raw.get("false_pass_count").cloned().unwrap_or(Json::Null),
        ),
        (
            "false_pass_rate_ppm",
            raw.get("false_pass_rate_ppm")
                .cloned()
                .unwrap_or(Json::Null),
        ),
        (
            "injected_positive_signal",
            raw.get("injected_positive_signal")
                .cloned()
                .unwrap_or(Json::Null),
        ),
        (
            "canonical_sha256",
            Json::String(artifacts.canonical_sha256.clone()),
        ),
        ("out_dir", Json::String(out_dir.display().to_string())),
        (
            "files",
            Json::Array(
                paths
                    .iter()
                    .map(|path| {
                        Json::String(
                            path.file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_default(),
                        )
                    })
                    .collect(),
            ),
        ),
    ]);
    println!("{}", summary.to_pretty_sorted_string());
    let all_detected = raw
        .get("all_detected")
        .and_then(Json::as_bool)
        .unwrap_or(false);
    let zero_false_pass = raw
        .get("zero_false_pass")
        .and_then(Json::as_bool)
        .unwrap_or(false);
    if !all_detected || !zero_false_pass {
        return Err(LabError::Invalid(
            "anti-cheat calibration suite failed its 100% detection / 0% false-pass contract"
                .into(),
        ));
    }
    Ok(())
}

fn run() -> LabResult<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        print!("{USAGE}");
        return Ok(());
    }
    match args[0].as_str() {
        "bench" => return run_bench(&args[1..]),
        "run-loop" => return run_loop_cli(&args[1..]),
        "run-experiment-b" => return run_experiment_b_cli(&args[1..]),
        "run-v11-benchmarks" => return run_v11_benchmarks_cli(&args[1..]),
        "run-experiment-c" => return run_experiment_c_cli(&args[1..]),
        "run-anti-cheat" => return run_anti_cheat_cli(&args[1..]),
        "run" => {
            let options = parse_options(&args[1..])?;
            if options.batch_dir.is_some() {
                return run_batch(&options);
            }
            return run_single(&options);
        }
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            return Ok(());
        }
        _ => {}
    }
    let options = parse_options(&args)?;
    if options.batch_dir.is_some() {
        run_batch(&options)
    } else {
        run_single(&options)
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("pm-parity-lab error: {error}");
            ExitCode::FAILURE
        }
    }
}
