//! Deployment contracts from the original Python topology and template suites.
use serde_json::Value;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}
fn template(name: &str) -> String {
    fs::read_to_string(root().join("deploy").join(name)).unwrap()
}
fn bind() -> String {
    template("pm-host.env.example")
        .lines()
        .find_map(|l| l.trim().strip_prefix("PROOFMESH_RUST_BIND="))
        .unwrap()
        .trim()
        .into()
}
fn proxies(text: &str) -> Vec<&str> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            (parts.next() == Some("reverse_proxy")).then(|| parts.next().unwrap())
        })
        .collect()
}

fn caddy() -> Command {
    let mut cmd = Command::new(env::var_os("CADDY_BIN").unwrap_or_else(|| "caddy".into()));
    for (key, _) in env::vars_os() {
        if key.to_string_lossy().starts_with("PROOFMESH_") {
            cmd.env_remove(key);
        }
    }
    cmd.env("PROOFMESH_DOMAIN", "example.test");
    cmd
}

#[cfg(target_os = "linux")]
struct CaddyServer(std::process::Child);

#[cfg(target_os = "linux")]
mod mcp_traffic;

#[cfg(target_os = "linux")]
impl Drop for CaddyServer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// Keep direct tests at the crate root so their libtest names stay unchanged.
include!("templates.rs");
include!("caddy_adapt.rs");
include!("cutover.rs");
include!("route_isolation.rs");
include!("http2.rs");
include!("workflows.rs");
include!("docs.rs");
