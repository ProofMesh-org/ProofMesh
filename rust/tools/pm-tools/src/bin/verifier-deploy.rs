//! Offline, split-role provisioning and explicit admission of trusted Lean queues.
//! No service management, database connection or PM write authority.
#[cfg(unix)]
#[path = "verifier_deploy/gate.rs"]
mod gate;
#[cfg(unix)]
#[path = "verifier_deploy/profile.rs"]
mod profile;

const USAGE: &str = "verifier-deploy (Linux)
  init NEW_KEYS
  render PROFILE KEYS NEW_DIRECTORY
  binding PM_ORIGIN PROJECT MANIFEST
  check HOST_DIRECTORY LANES PM_ORIGIN
  select HOST_DIRECTORY LANES PM_ORIGIN NEW_HOST_ENV
  probe HOST_DIRECTORY LANE [MODULE APPROVED_SOURCE_FILE]

LANES is a comma-separated subset of AXIOMS,L2,BUILD_L1,BUILD_L2,CERTIFICATE.
binding only prints a proposed PUT body. check and select issue GETs only.
probe sends one explicit test job to the selected queue, never to PM.
select also requires a successful signed probe from the last 24 hours.";

type Result<T> = std::result::Result<T, &'static str>;

#[cfg(unix)]
fn run(args: Vec<String>) -> Result<()> {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["init", path] => profile::init(path),
        ["render", plan, keys, out] => profile::render(plan, keys, out),
        ["binding", origin, project, manifest] => gate::binding(origin, project, manifest),
        ["check", dir, lanes, origin] => gate::select(dir, lanes, origin, None),
        ["select", dir, lanes, origin, output] => gate::select(dir, lanes, origin, Some(output)),
        ["probe", dir, lane] => gate::probe(dir, lane, None),
        ["probe", dir, lane, name, path] => gate::probe(dir, lane, Some((name, path))),
        ["--help" | "-h"] => {
            println!("{USAGE}");
            Ok(())
        }
        _ => Err(USAGE),
    }
}

#[cfg(not(unix))]
fn run(_: Vec<String>) -> Result<()> {
    Err(USAGE)
}

fn main() -> std::process::ExitCode {
    match run(std::env::args().skip(1).collect()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("verifier-deploy: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
