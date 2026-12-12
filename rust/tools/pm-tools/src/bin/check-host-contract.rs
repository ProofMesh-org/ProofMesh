use pm_tools::host_contract::check_host_contract_with_task;
use std::{env, process::ExitCode};

fn main() -> ExitCode {
    let mut base = env::var("PROOFMESH_BASE_URL").ok();
    let mut task = env::var("PROOFMESH_CONTRACT_TASK_ID").ok();
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--help" || arg == "-h" {
            println!("Usage: check-host-contract [--base-url URL] [--task-id ID]");
            return ExitCode::SUCCESS;
        }
        let (name, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v.to_string())));
        let dest = match name {
            "--base-url" => &mut base,
            "--task-id" => &mut task,
            _ => {
                eprintln!("check-host-contract: unrecognized argument {name}");
                return ExitCode::from(2);
            }
        };
        let Some(value) = inline.or_else(|| args.next().filter(|s| !s.starts_with('-'))) else {
            eprintln!("check-host-contract: {name} expected one argument");
            return ExitCode::from(2);
        };
        *dest = Some(value);
    }
    let Some(base) = base.filter(|s| !s.is_empty()) else {
        eprintln!("check-host-contract: provide --base-url or set PROOFMESH_BASE_URL");
        return ExitCode::from(2);
    };
    let member = env::var("PROOFMESH_CONTRACT_MEMBER_TOKEN").unwrap_or_default();
    let verifier = env::var("PROOFMESH_CONTRACT_VERIFIER_TOKEN").unwrap_or_default();
    match check_host_contract_with_task(&base, &member, &verifier, task.as_deref()) {
        Ok(()) => {
            println!("PASS ProofMesh Host contract (6 endpoints)");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("FAIL {error}");
            ExitCode::FAILURE
        }
    }
}
