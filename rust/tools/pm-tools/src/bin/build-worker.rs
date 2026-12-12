fn main() -> std::process::ExitCode {
    pm_tools::worker_bundle::run_with(std::env::args().skip(1))
}
