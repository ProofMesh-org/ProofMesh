//! CLI for the pure-Rust success-proof-case miner (#725).
//!
//! ```text
//! pm-success-miner index --corpus-root <dir> [--corpus-root <dir> ...] --out <index.json>
//! pm-success-miner mine --index <index.json> --target <profile|profile.json> \
//!     [--exclude-grh] [--top <N>] --out <report.json>
//! ```
//!
//! Exit codes: 0 success, 2 usage error, 1 runtime error.

use pm_success_miner::{
    build_index_from_roots, effective_exclude_grh, mine, MineOptions, SuccessIndex, TargetProfile,
    MAX_TOP,
};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

const USAGE: &str = "\
pm-success-miner - pure-Rust success-proof-case miner (#725)

USAGE:
  pm-success-miner index --corpus-root <dir> [--corpus-root <dir> ...] --out <index.json>
  pm-success-miner mine --index <index.json> --target <profile|profile.json> \\
      [--exclude-grh] [--top <N>] --out <report.json>
  pm-success-miner --help
  pm-success-miner --version

index
  Recursively scans .lean files, skipping .lake/, .git/ and target/, excludes
  files with unproved sorry/admit or custom axioms outside comments, and writes
  a deterministic canonical JSON index with canonical_sha256.

mine
  Scores indexed cases against a target obstacle profile, audits the migration
  gap (reusable_components, missing_bridge_lemmas, R0/R1/R2), and lists Top-K
  cross-problem cases plus a ranked table of special-purpose tool proposals.
  Built-in profiles: strong_goldbach_reflected_parity,
  blue_linnik_short_shift_minor_arc, harman_bilinear_sieve_improvement.
";

#[derive(Debug)]
enum CliError {
    Usage(String),
    Runtime(String),
}

fn take_value(
    args: &[String],
    i: &mut usize,
    inline: Option<String>,
    flag: &str,
) -> Result<String, CliError> {
    if let Some(value) = inline {
        if value.is_empty() {
            return Err(CliError::Usage(format!(
                "{flag} requires a non-empty value"
            )));
        }
        return Ok(value);
    }
    *i += 1;
    match args.get(*i) {
        Some(value) => Ok(value.clone()),
        None => Err(CliError::Usage(format!("{flag} requires a value"))),
    }
}

fn split_flag(arg: &str) -> (&str, Option<String>) {
    match arg.split_once('=') {
        Some((name, value)) => (name, Some(value.to_string())),
        None => (arg, None),
    }
}

fn index_command(args: &[String]) -> Result<(), CliError> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut out: Option<PathBuf> = None;
    let mut i = 0usize;
    while i < args.len() {
        let (name, inline) = split_flag(&args[i]);
        match name {
            "--corpus-root" => {
                let value = take_value(args, &mut i, inline, "--corpus-root")?;
                roots.push(PathBuf::from(value));
            }
            "--out" => {
                let value = take_value(args, &mut i, inline, "--out")?;
                out = Some(PathBuf::from(value));
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            other => {
                return Err(CliError::Usage(format!(
                    "unexpected argument {other} for `index`"
                )));
            }
        }
        i += 1;
    }
    let out = out.ok_or_else(|| CliError::Usage("`index` requires --out <index.json>".into()))?;
    if roots.is_empty() {
        return Err(CliError::Usage(
            "`index` requires at least one --corpus-root <dir>".into(),
        ));
    }
    let started = Instant::now();
    let (index, roots_scan) = build_index_from_roots(&roots).map_err(CliError::Runtime)?;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    index.write_to_path(&out).map_err(CliError::Runtime)?;
    let corpus = &index.corpus;
    println!("command=index");
    for summary in &roots_scan {
        println!(
            "root source={} files_scanned={} files_indexed={} skipped_dirs={}",
            summary.source, summary.files_scanned, summary.files_indexed, summary.skipped_dirs
        );
    }
    println!(
        "corpus files_scanned={} files_indexed={} files_excluded_sorry={} files_excluded_axiom={} files_unreadable={} bytes_scanned={}",
        corpus.files_scanned,
        corpus.files_indexed,
        corpus.files_excluded_sorry,
        corpus.files_excluded_axiom,
        corpus.files_unreadable,
        corpus.bytes_scanned
    );
    println!(
        "declarations total={} unconditional={} conditional={} assumes_grh={} assumes_rh={} assumes_eh={}",
        corpus.declarations,
        corpus.unconditional_declarations,
        corpus.conditional_declarations,
        corpus.assumes_grh_declarations,
        corpus.assumes_rh_declarations,
        corpus.assumes_eh_declarations
    );
    println!("canonical_sha256={}", index.canonical_sha256);
    println!("out={}", out.display());
    println!("elapsed_ms={elapsed_ms:.3}");
    Ok(())
}

fn mine_command(args: &[String]) -> Result<(), CliError> {
    let mut index_path: Option<PathBuf> = None;
    let mut target: Option<String> = None;
    let mut exclude_grh = false;
    let mut top: Option<usize> = None;
    let mut out: Option<PathBuf> = None;
    let mut i = 0usize;
    while i < args.len() {
        let (name, inline) = split_flag(&args[i]);
        match name {
            "--index" => {
                let value = take_value(args, &mut i, inline, "--index")?;
                index_path = Some(PathBuf::from(value));
            }
            "--target" => {
                let value = take_value(args, &mut i, inline, "--target")?;
                target = Some(value);
            }
            "--exclude-grh" => {
                if inline.is_some() {
                    return Err(CliError::Usage(
                        "--exclude-grh does not take a value".into(),
                    ));
                }
                exclude_grh = true;
            }
            "--top" => {
                let value = take_value(args, &mut i, inline, "--top")?;
                let parsed: usize = value
                    .parse()
                    .map_err(|_| CliError::Usage("--top must be a positive integer".into()))?;
                if parsed == 0 || parsed > MAX_TOP {
                    return Err(CliError::Usage(format!(
                        "--top must be an integer from 1 to {MAX_TOP}"
                    )));
                }
                top = Some(parsed);
            }
            "--out" => {
                let value = take_value(args, &mut i, inline, "--out")?;
                out = Some(PathBuf::from(value));
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            other => {
                return Err(CliError::Usage(format!(
                    "unexpected argument {other} for `mine`"
                )));
            }
        }
        i += 1;
    }
    let index_path =
        index_path.ok_or_else(|| CliError::Usage("`mine` requires --index <index.json>".into()))?;
    let target =
        target.ok_or_else(|| CliError::Usage("`mine` requires --target <profile>".into()))?;
    let out = out.ok_or_else(|| CliError::Usage("`mine` requires --out <report.json>".into()))?;
    let profile = TargetProfile::from_arg(&target).map_err(CliError::Usage)?;
    let top = top.unwrap_or(pm_success_miner::DEFAULT_TOP);

    let started = Instant::now();
    let index = SuccessIndex::from_path(&index_path).map_err(CliError::Runtime)?;
    let options = MineOptions { exclude_grh, top };
    let report = mine(&index, &profile, &options).map_err(CliError::Runtime)?;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let bytes = report.to_pretty_json();
    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| CliError::Runtime(format!("create {}: {e}", parent.display())))?;
        }
    }
    std::fs::write(&out, bytes)
        .map_err(|e| CliError::Runtime(format!("write report {}: {e}", out.display())))?;

    let audit = &report.migration_gap_audit;
    println!("command=mine");
    println!("target_profile={}", profile.name);
    println!(
        "exclude_grh={} top={} index_sha256={}",
        effective_exclude_grh(&profile, exclude_grh),
        top,
        index.canonical_sha256
    );
    println!(
        "reachability_class={} requirement_coverage={} covered_requirements={} missing_requirements={}",
        audit.reachability_class,
        audit.unconditional_requirement_coverage,
        audit.covered_requirements,
        audit.missing_requirements
    );
    println!(
        "reusable_components={} missing_bridge_lemmas={} top_cases={} tool_proposals={}",
        audit.reusable_components.len(),
        audit.missing_bridge_lemmas.len(),
        report.top_cases.len(),
        report.tool_proposals.len()
    );
    for (i, ranked) in report.top_cases.iter().take(5).enumerate() {
        println!(
            "top{} id={} decl={} score={} coverage={} repo={} role={}",
            i + 1,
            ranked.case.id,
            ranked.case.qualified_name,
            ranked.score,
            ranked.technique_coverage,
            ranked.case.corpus_source,
            ranked.case.proof_role
        );
    }
    for proposal in report.tool_proposals.iter().take(5) {
        println!(
            "proposal{} id={} routes={} cooccurrence={} priority={} requirements={}",
            proposal.rank,
            proposal.proposal_id,
            proposal.blocked_route_coverage,
            proposal.cooccurrence_count,
            proposal.priority_score,
            proposal.target_requirement_ids.join(",")
        );
    }
    println!("report_canonical_sha256={}", report.canonical_sha256);
    println!("out={}", out.display());
    println!("elapsed_ms={elapsed_ms:.3}");
    Ok(())
}

fn run(args: &[String]) -> Result<(), CliError> {
    if args.is_empty() {
        return Err(CliError::Usage("missing command".into()));
    }
    match args[0].as_str() {
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            Ok(())
        }
        "-V" | "--version" | "version" => {
            println!("pm-success-miner {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "index" => index_command(&args[1..]),
        "mine" => mine_command(&args[1..]),
        other => Err(CliError::Usage(format!("unknown command {other}"))),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(CliError::Usage(message)) => {
            eprintln!("error: {message}");
            eprintln!("run `pm-success-miner --help` for usage");
            ExitCode::from(2)
        }
        Err(CliError::Runtime(message)) => {
            eprintln!("error: {message}");
            ExitCode::from(1)
        }
    }
}
