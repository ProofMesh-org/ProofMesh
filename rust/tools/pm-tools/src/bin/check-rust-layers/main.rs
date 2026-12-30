//! Enforce production dependency and source boundaries without building the target workspace.

mod architecture;
mod boundaries;
mod self_test;
mod source;

use boundaries::check;
use self_test::self_test;
use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_owned();
    let mut test = false;
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--self-test" {
            test = true;
        } else if arg == "--rust-root" {
            let Some(path) = args
                .next()
                .filter(|value| !value.to_string_lossy().starts_with('-'))
            else {
                eprintln!("--rust-root requires a path");
                return ExitCode::from(2);
            };
            root = path.into();
        } else if let Some(path) = arg.to_str().and_then(|s| s.strip_prefix("--rust-root=")) {
            root = PathBuf::from(path);
        } else if arg == "--help" || arg == "-h" {
            println!("Usage: check-rust-layers [--rust-root PATH] [--self-test]");
            return ExitCode::SUCCESS;
        } else {
            eprintln!("unknown argument: {}", arg.to_string_lossy());
            return ExitCode::from(2);
        }
    }
    let result = if test {
        self_test().map_err(|e| e.to_string())
    } else {
        check(&root).and_then(|errors| {
            if errors.is_empty() {
                println!("Rust 3-layer boundary check OK ({})", root.display());
                Ok(())
            } else {
                Err(format!(
                    "Rust layer boundary violations detected:\n  - {}",
                    errors.join("\n  - ")
                ))
            }
        })
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}
