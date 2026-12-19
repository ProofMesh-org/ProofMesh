//! Isolated-stack write drill: real PostgreSQL 16 + Rust Host + fixed compat Host.
//!
//! Usage:
//!   PROOFMESH_DATABASE_URL=postgresql://... PROOFMESH_REQUIRE_PG_TEST=1 \
//!     check-exploration-handoff PM_HOST COMPAT_CHECKOUT [TRACE_JSONL]
//!
//! The drill creates one temporary schema, random member tokens and two test
//! tasks (`ci725_target`, `ci725_boundary`); all orders/claims/events/decisions/
//! handoffs go through the Rust Host HTTP `/mcp` entry. It never reads or writes
//! production. `TRACE_JSONL` is optional; TRACE_JSON lines are always printed.
//! The stop method is Ctrl-C/killing the process: both child hosts are killed
//! on drop and the temporary schema is dropped on normal exit.

use std::path::PathBuf;
use std::process::ExitCode;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let Some(pm_host) = args.next() else {
        eprintln!("usage: check-exploration-handoff PM_HOST COMPAT_CHECKOUT [TRACE_JSONL]");
        return ExitCode::from(2);
    };
    if pm_host == "--help" || pm_host == "-h" {
        println!("usage: check-exploration-handoff PM_HOST COMPAT_CHECKOUT [TRACE_JSONL]");
        println!("requires PROOFMESH_DATABASE_URL and PROOFMESH_REQUIRE_PG_TEST=1");
        println!("runs the real Rust Host + fixed compat Python Host exploration handoff drill");
        println!("all write calls go through the isolated Rust /mcp; mock verifier, no Lean proof");
        return ExitCode::SUCCESS;
    }
    let Some(compat_checkout) = args.next() else {
        eprintln!("usage: check-exploration-handoff PM_HOST COMPAT_CHECKOUT [TRACE_JSONL]");
        return ExitCode::from(2);
    };
    let trace = args.next().map(PathBuf::from);
    if args.next().is_some() {
        eprintln!("usage: check-exploration-handoff PM_HOST COMPAT_CHECKOUT [TRACE_JSONL]");
        return ExitCode::from(2);
    }
    let options = pm_tools::exploration_drill::DrillOptions {
        pm_host: PathBuf::from(pm_host),
        compat_checkout: PathBuf::from(compat_checkout),
        trace,
    };
    match pm_tools::exploration_drill::run(options).await {
        Ok(summary) => {
            println!("{summary}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("check-exploration-handoff: {error}");
            ExitCode::FAILURE
        }
    }
}
