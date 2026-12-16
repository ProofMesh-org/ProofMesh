//! CLI for the E5 unattended research campaign daemon v1.3 (#725).
//!
//! ```text
//! pm-parity-daemon run-campaign --spec <campaign.json> --state-dir <dir> \
//!     --max-seconds <sec> --max-memory-mb <mb>
//! pm-parity-daemon resume-campaign --state-dir <dir>
//! pm-parity-daemon run-gap-campaign --out-dir <results_dir> --state-dir <dir> \
//!     [--gap-spec <gap_spec.json>] [--seed <n>] [--stage search|holdout|all] \
//!     [--max-seconds <sec>] [--prefix <name>]
//! ```
//!
//! A graceful circuit-breaker stop (time / memory / candidate budget) exits 0
//! and reports its status in the JSON summary; invalid arguments exit 2;
//! fatal state, spec or I/O errors exit 1.

use pm_parity_daemon::{
    resume_campaign, run_campaign, run_gap_campaign, DaemonError, GapRunOptions, GapStage,
    RunOptions,
};
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "\
pm-parity-daemon 1.3.0 — E5 unattended research campaign daemon (#725)

USAGE:
  pm-parity-daemon run-campaign --spec <campaign.json> --state-dir <dir> \\
      --max-seconds <sec> --max-memory-mb <mb>
  pm-parity-daemon resume-campaign --state-dir <dir>
  pm-parity-daemon run-gap-campaign --out-dir <results_dir> --state-dir <dir> \\
      [--gap-spec <gap_spec.json>] [--seed <n>] [--stage search|holdout|all] \\
      [--max-seconds <sec>] [--prefix <name>]
  pm-parity-daemon --help

run-campaign validates the campaign queue, runs the shared failure-ledger
barrier pre-flight before every task, executes each pm-parity-lab subtask
(probe / frozen holdout / v1.1 inequality chain / dual representation), and
writes an atomic self-verifying checkpoint after every completed subtask.
Completed tasks yield sign-off-only promotion request packets
(requires_reflector_signoff=true, promoted=false); the daemon never promotes.

resume-campaign reloads the sealed checkpoint from <dir>, skips every completed
subtask without recomputing it, and continues the remaining queue under the
persisted resource guards.

run-gap-campaign executes the gap-driven Experiment D campaign (#725 Round 6):
it reads gap_spec.json from --out-dir (or --gap-spec), generates the
cross-family candidate pool, applies the shared barrier-ledger pre-flight, the
five-class anti-cheat prechecks and the modulus_support_symmetry gate, runs
the Stage 1 search on the mod-6 full-coverage search set, freezes the Top-K
manifest and runs the Stage 2 blind holdout plus the champion large-N check.
Every committed candidate or holdout slot is durable, SHA-256 chained and
never recomputed on resume.  Stage 1 and the holdout can run in separate
invocations (--stage search then --stage holdout) so the search and holdout
peak memory are recorded separately.  A time budget stop is graceful and
resumable.

CIRCUIT BREAKERS:
  --max-seconds <sec>      per-invocation wall-clock guard (0 halts immediately)
  --max-memory-mb <mb>     per-invocation RSS watermark; 0 halts immediately
  candidate_budget         cumulative candidate-count budget from the spec
  A breaker stop is graceful: the checkpoint is written and the command exits 0
  with status time_budget_exhausted / memory_watermark_exceeded /
  candidate_budget_exhausted.
  --max-seconds <sec> on run-gap-campaign is an optional per-invocation wall
  budget; hitting it stops at the next committed batch/slot with status
  time_budget_exhausted and exit 0.

EXIT CODES:
  0  completed, or stopped gracefully by a resource circuit breaker
  1  fatal error (invalid spec, tampered checkpoint, I/O failure)
  2  invalid command line
";

#[derive(Debug, Default)]
struct Options {
    spec: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    max_seconds: Option<u64>,
    max_memory_mb: Option<u64>,
}

#[derive(Debug, Default)]
struct GapOptions {
    out_dir: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    gap_spec: Option<PathBuf>,
    seed: Option<u64>,
    stage: Option<String>,
    max_seconds: Option<u64>,
    prefix: Option<String>,
}

fn take_value(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("{flag} requires a value"))
}

fn parse_run(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut index = 0usize;
    while index < args.len() {
        match args[index].as_str() {
            "--spec" => options.spec = Some(PathBuf::from(take_value(args, &mut index, "--spec")?)),
            "--state-dir" => {
                options.state_dir =
                    Some(PathBuf::from(take_value(args, &mut index, "--state-dir")?))
            }
            "--max-seconds" => {
                let raw = take_value(args, &mut index, "--max-seconds")?;
                options.max_seconds = Some(raw.parse::<u64>().map_err(|_| {
                    format!("--max-seconds must be a non-negative integer, got '{raw}'")
                })?);
            }
            "--max-memory-mb" => {
                let raw = take_value(args, &mut index, "--max-memory-mb")?;
                options.max_memory_mb = Some(raw.parse::<u64>().map_err(|_| {
                    format!("--max-memory-mb must be a non-negative integer, got '{raw}'")
                })?);
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
        index += 1;
    }
    if options.spec.is_none() {
        return Err("--spec is required".to_string());
    }
    if options.state_dir.is_none() {
        return Err("--state-dir is required".to_string());
    }
    if options.max_seconds.is_none() {
        return Err("--max-seconds is required".to_string());
    }
    if options.max_memory_mb.is_none() {
        return Err("--max-memory-mb is required".to_string());
    }
    Ok(options)
}

fn parse_resume(args: &[String]) -> Result<PathBuf, String> {
    let mut state_dir: Option<PathBuf> = None;
    let mut index = 0usize;
    while index < args.len() {
        match args[index].as_str() {
            "--state-dir" => {
                state_dir = Some(PathBuf::from(take_value(args, &mut index, "--state-dir")?))
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
        index += 1;
    }
    state_dir.ok_or_else(|| "--state-dir is required".to_string())
}

fn parse_gap_run(args: &[String]) -> Result<GapOptions, String> {
    let mut options = GapOptions::default();
    let mut index = 0usize;
    while index < args.len() {
        match args[index].as_str() {
            "--out-dir" => {
                options.out_dir = Some(PathBuf::from(take_value(args, &mut index, "--out-dir")?))
            }
            "--state-dir" => {
                options.state_dir =
                    Some(PathBuf::from(take_value(args, &mut index, "--state-dir")?))
            }
            "--gap-spec" => {
                options.gap_spec = Some(PathBuf::from(take_value(args, &mut index, "--gap-spec")?))
            }
            "--seed" => {
                let raw = take_value(args, &mut index, "--seed")?;
                options.seed =
                    Some(raw.parse::<u64>().map_err(|_| {
                        format!("--seed must be a non-negative integer, got '{raw}'")
                    })?);
            }
            "--stage" => options.stage = Some(take_value(args, &mut index, "--stage")?),
            "--max-seconds" => {
                let raw = take_value(args, &mut index, "--max-seconds")?;
                options.max_seconds = Some(raw.parse::<u64>().map_err(|_| {
                    format!("--max-seconds must be a non-negative integer, got '{raw}'")
                })?);
            }
            "--prefix" => options.prefix = Some(take_value(args, &mut index, "--prefix")?),
            other => return Err(format!("unknown argument '{other}'")),
        }
        index += 1;
    }
    if options.out_dir.is_none() {
        return Err("--out-dir is required".to_string());
    }
    if options.state_dir.is_none() {
        return Err("--state-dir is required".to_string());
    }
    Ok(options)
}

fn report<T: serde::Serialize>(outcome: &T) -> ExitCode {
    match serde_json::to_string(outcome) {
        Ok(line) => println!("{line}"),
        Err(error) => {
            eprintln!("error: failed to serialize outcome: {error}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

fn fail(error: impl std::fmt::Display, code: u8) -> ExitCode {
    eprintln!("error: {error}");
    ExitCode::from(code)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first() else {
        eprint!("{USAGE}");
        return ExitCode::from(2);
    };
    let rest = &args[1..];
    match command.as_str() {
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        "run-campaign" => {
            let options = match parse_run(rest) {
                Ok(options) => options,
                Err(error) => return fail(error, 2),
            };
            let spec = options.spec.expect("validated");
            let state_dir = options.state_dir.expect("validated");
            let limits = RunOptions {
                max_seconds: options.max_seconds.expect("validated"),
                max_memory_mb: options.max_memory_mb.expect("validated"),
            };
            match run_campaign(&spec, &state_dir, &limits) {
                Ok(outcome) => report(&outcome),
                Err(error) => fail(error, 1),
            }
        }
        "resume-campaign" => {
            let state_dir = match parse_resume(rest) {
                Ok(state_dir) => state_dir,
                Err(error) => return fail(error, 2),
            };
            match resume_campaign(&state_dir) {
                Ok(outcome) => report(&outcome),
                Err(error) => fail(error, 1),
            }
        }
        "run-gap-campaign" => {
            let options = match parse_gap_run(rest) {
                Ok(options) => options,
                Err(error) => return fail(error, 2),
            };
            let out_dir = options.out_dir.expect("validated");
            let state_dir = options.state_dir.expect("validated");
            let stage = match options.stage.as_deref() {
                Some(raw) => match GapStage::parse(raw) {
                    Ok(stage) => stage,
                    Err(error) => return fail(error, 2),
                },
                None => GapStage::All,
            };
            let run_options = GapRunOptions {
                gap_spec: options.gap_spec,
                seed: options.seed,
                stage,
                max_seconds: options.max_seconds,
                prefix: options.prefix,
            };
            match run_gap_campaign(&out_dir, &state_dir, &run_options) {
                Ok(outcome) => report(&outcome),
                Err(error) => fail(error, 1),
            }
        }
        other => fail(format!("unknown command '{other}'\n{USAGE}"), 2),
    }
}

// Keep DaemonError referenced for callers that match on error types.
#[allow(dead_code)]
fn _error_type_anchor(error: DaemonError) -> String {
    error.message
}
